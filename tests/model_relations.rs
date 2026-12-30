use crate::support::statements;
use laravel::config::database::ConnectionConfig;
use laravel::db;
use laravel::model::{
    BelongsTo, BelongsToMany, Fill, HasMany, HasOne, Joined, ModelList, Relation, SyncChanges, create, join_row,
    joined, model, update,
};
use laravel::stream::{BoxStream, TryStreamExt};
use laravel::testing::prelude::*;
use laravel::time::Timestamp;
use laravel::validation::Sometimes;
use serde::Deserialize;
use serde_json::json;

#[model]
#[derive(Deserialize)]
pub struct User {
    pub id: i64,
    pub name: String,
    #[has_many]
    pub posts: HasMany<Post>,
    #[has_one]
    pub profile: HasOne<Option<Profile>>,
    #[belongs_to_many]
    pub roles: BelongsToMany<Role, Membership>,
}

#[model]
#[derive(Deserialize)]
pub struct Role {
    pub id: i64,
    pub name: String,
    pub created_at: Timestamp,
    #[belongs_to_many]
    pub users: BelongsToMany<User, Membership>,
}

/// A row of `role_user`, whose `created_at` shares its name with a column of `roles`, and whose
/// `id` the database generates.
#[derive(PartialEq, Deserialize)]
#[join_row(table = "role_user")]
pub struct Membership {
    pub id: i64,
    pub level: String,
    pub expires_at: Option<Timestamp>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

#[model]
#[derive(Deserialize)]
pub struct Profile {
    pub id: i64,
    pub user_id: i64,
    pub bio: String,
}

#[model]
#[derive(Deserialize)]
pub struct Post {
    pub id: i64,
    pub user_id: i64,
    pub editor_id: Option<i64>,
    pub title: String,
    #[default]
    pub votes: i64,
    #[belongs_to]
    pub user: BelongsTo<User>,
    #[belongs_to]
    pub editor: BelongsTo<Option<User>>,
    #[has_many]
    pub comments: HasMany<Comment>,
    #[belongs_to_many]
    pub tags: BelongsToMany<Tag>,
}

#[model]
#[derive(Deserialize)]
pub struct Comment {
    pub id: i64,
    pub post_id: i64,
    pub body: String,
}

#[model]
#[derive(Deserialize)]
pub struct Tag {
    pub id: i64,
    pub name: String,
    #[belongs_to_many]
    pub posts: BelongsToMany<Post>,
}

#[model(table = "categories")]
pub struct Category {
    pub id: i64,
    pub parent_id: Option<i64>,
    pub name: String,
    #[belongs_to(foreign_key = "parent_id")]
    pub parent: BelongsTo<Option<Category>>,
    #[has_many(foreign_key = "parent_id")]
    pub children: HasMany<Category>,
}

#[model(table = "users")]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Writer {
    pub id: i64,
    pub name: String,
    #[has_many(foreign_key = "user_id")]
    pub blog_posts: HasMany<Post>,
}

/// Models whose relations, `User::post_tags` and `UserPost::tags`, snake-case to the same name.
mod similar_relation_names {
    use laravel::model::{BelongsToMany, HasMany, model};

    use super::{Post, Tag};

    #[model(table = "users")]
    pub struct User {
        pub id: i64,
        pub name: String,
        #[has_many(foreign_key = "user_id")]
        pub post_tags: HasMany<Post>,
    }

    #[model(table = "posts")]
    pub struct UserPost {
        pub id: i64,
        pub user_id: i64,
        pub title: String,
        #[belongs_to_many(table = "post_tag", foreign_join_key = "post_id")]
        pub tags: BelongsToMany<Tag>,
    }
}

#[derive(Fill)]
#[fills(Post)]
pub struct NewPost {
    pub title: String,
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

/// Taylor has 3 posts, Abigail 1, and James none. Taylor's posts have 3, 1, and 0 comments, and
/// one comment belongs to no post. Post 1 has tags 1 and 2, post 2 has tag 2.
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
        .create("profiles", |table| {
            table.id();
            table.big_integer("user_id");
            table.string("bio");
        })
        .await?;
    connection
        .schema()
        .create("posts", |table| {
            table.id();
            table.big_integer("user_id");
            table.big_integer("editor_id").nullable();
            table.string("title");
            table.big_integer("votes").default(0);
        })
        .await?;
    connection
        .schema()
        .create("comments", |table| {
            table.id();
            table.big_integer("post_id");
            table.string("body");
        })
        .await?;
    connection
        .schema()
        .create("tags", |table| {
            table.id();
            table.string("name");
        })
        .await?;
    connection
        .schema()
        .create("post_tag", |table| {
            table.big_integer("post_id");
            table.big_integer("tag_id");
            table.boolean("pinned").default(false);
        })
        .await?;
    connection
        .schema()
        .create("categories", |table| {
            table.id();
            table.big_integer("parent_id").nullable();
            table.string("name");
        })
        .await?;

    db::table("users")
        .insert([
            db::values! { name: "Taylor" },
            db::values! { name: "Abigail" },
            db::values! { name: "James" },
        ])
        .await?;
    db::table("profiles")
        .insert(db::values! { user_id: 2, bio: "Hi" })
        .await?;
    db::table("posts")
        .insert([
            db::values! { user_id: 1, editor_id: 2, title: "One", votes: 10 },
            db::values! { user_id: 1, editor_id: None::<i64>, title: "Two", votes: 30 },
            db::values! { user_id: 1, editor_id: None::<i64>, title: "Three", votes: 20 },
            db::values! { user_id: 2, editor_id: None::<i64>, title: "Four", votes: 5 },
        ])
        .await?;
    db::table("comments")
        .insert([
            db::values! { post_id: 1, body: "a" },
            db::values! { post_id: 1, body: "b" },
            db::values! { post_id: 1, body: "c" },
            db::values! { post_id: 2, body: "d" },
            db::values! { post_id: 99, body: "orphan" },
        ])
        .await?;
    db::table("tags")
        .insert([
            db::values! { name: "rust" },
            db::values! { name: "php" },
            db::values! { name: "go" },
        ])
        .await?;
    db::table("post_tag")
        .insert([
            db::values! { post_id: 1, tag_id: 1 },
            db::values! { post_id: 1, tag_id: 2 },
            db::values! { post_id: 2, tag_id: 2 },
        ])
        .await?;
    db::table("categories")
        .insert([
            db::values! { parent_id: None::<i64>, name: "Root" },
            db::values! { parent_id: 1, name: "Child" },
            db::values! { parent_id: None::<i64>, name: "Lonely" },
        ])
        .await?;

    Ok(())
}

fn titles(posts: &[Post]) -> Vec<&str> {
    posts.iter().map(|post| post.title.as_str()).collect()
}

fn names<'a>(users: impl IntoIterator<Item = &'a User>) -> Vec<&'a str> {
    users.into_iter().map(|user| user.name.as_str()).collect()
}

#[tokio::test]
async fn eager_loading_fills_each_parents_relations() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let users = User::query()
                .with(User::posts)
                .with(User::profile)
                .order_by(User::id)
                .get()
                .await?;
            let posts: Vec<Vec<&str>> = users.iter().map(|user| titles(&user.posts)).collect();
            assert_eq!(posts, [vec!["One", "Two", "Three"], vec!["Four"], vec![]]);
            let bios: Vec<Option<&str>> = users
                .iter()
                .map(|user| user.profile.as_ref().map(|profile| profile.bio.as_str()))
                .collect();
            assert_eq!(bios, [None, Some("Hi"), None]);

            let posts = Post::query()
                .with(Post::user)
                .with(Post::editor)
                .with(Post::tags)
                .order_by(Post::id)
                .get()
                .await?;
            let authors: Vec<&str> = posts.iter().map(|post| post.user.name.as_str()).collect();
            assert_eq!(authors, ["Taylor", "Taylor", "Taylor", "Abigail"]);
            let editors: Vec<Option<&str>> = posts
                .iter()
                .map(|post| post.editor.as_ref().map(|editor| editor.name.as_str()))
                .collect();
            assert_eq!(editors, [Some("Abigail"), None, None, None]);
            let tags: Vec<Vec<&str>> = posts
                .iter()
                .map(|post| post.tags.iter().map(|tag| tag.name.as_str()).collect())
                .collect();
            assert_eq!(tags, [vec!["rust", "php"], vec!["php"], vec![], vec![]]);

            let tag = Tag::query().with(Tag::posts).find_or_fail(2).await?;
            assert_eq!(titles(&tag.posts), ["One", "Two"]);

            Ok(())
        })
        .await
}

#[tokio::test]
async fn each_level_of_a_nested_eager_load_runs_one_query() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let (users, sql) = statements(async || {
                User::query()
                    .with(User::posts.with(Post::comments))
                    .order_by(User::id)
                    .get()
                    .await
            })
            .await?;
            assert_eq!(sql.len(), 3, "users, posts, and comments: {sql:#?}");
            let comments: Vec<Vec<usize>> = users
                .iter()
                .map(|user| user.posts.iter().map(|post| post.comments.len()).collect())
                .collect();
            assert_eq!(comments, [vec![3, 1, 0], vec![0], vec![]]);

            Ok(())
        })
        .await
}

#[tokio::test]
async fn repeated_eager_loads_of_a_relation_load_it_once_with_every_nested_relation() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let (users, sql) = statements(async || {
                User::query()
                    .with(User::posts.with(Post::comments))
                    .with(User::posts.with(Post::tags))
                    .with(User::posts)
                    .order_by(User::id)
                    .get()
                    .await
            })
            .await?;
            assert_eq!(sql.len(), 4, "users, posts, comments, and tags: {sql:#?}");
            let post = &users[0].posts[0];
            assert_eq!((post.comments.len(), post.tags.len()), (3, 2));

            let users = User::query()
                .with(User::posts.query(|posts| posts.filter(Post::votes.gt(10))))
                .with(User::posts.with(Post::comments))
                .order_by(User::id)
                .get()
                .await?;
            assert_eq!(
                titles(&users[0].posts),
                ["Two", "Three"],
                "a load without clauses keeps them"
            );
            assert_eq!(users[0].posts[0].comments.len(), 1);

            let users = User::query()
                .with(User::posts.query(|posts| posts.filter(Post::votes.gt(10))))
                .with(User::posts.query(|posts| posts.filter(Post::votes.le(10))))
                .order_by(User::id)
                .get()
                .await?;
            assert_eq!(titles(&users[0].posts), ["One"], "the later clauses apply");

            let mut users = User::query().order_by(User::id).get().await?;
            let ((), sql) = statements(async || {
                users
                    .load(User::posts.with(Post::tags).with(Post::tags.with(Tag::posts)))
                    .await
            })
            .await?;
            assert_eq!(sql.len(), 3, "posts, tags, and the tags' posts: {sql:#?}");
            assert_eq!(titles(&users[0].posts[0].tags[0].posts), ["One"]);

            Ok(())
        })
        .await
}

#[tokio::test]
async fn required_eager_loads_keep_only_parents_with_matching_rows() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let users = User::query()
                .with_required(User::posts)
                .order_by(User::id)
                .get()
                .await?;
            assert_eq!(names(&users), ["Taylor", "Abigail"]);
            assert_eq!(titles(&users[0].posts), ["One", "Two", "Three"]);
            assert_eq!(titles(&users[1].posts), ["Four"]);

            let users = User::query()
                .with_where(User::posts, Post::votes.gt(10))
                .order_by(User::id)
                .get()
                .await?;
            assert_eq!(names(&users), ["Taylor", "Abigail", "James"]);
            assert_eq!(titles(&users[0].posts), ["Two", "Three"]);
            assert!(users[1].posts.is_empty());
            assert!(users[2].posts.is_empty());

            let users = User::query()
                .with_required_where(User::posts, Post::votes.gt(10))
                .get()
                .await?;
            assert_eq!(names(&users), ["Taylor"]);
            assert_eq!(titles(&users[0].posts), ["Two", "Three"]);

            Ok(())
        })
        .await
}

#[tokio::test]
async fn counting_and_loading_matching_rows_on_a_list_and_a_single_model() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let mut users = User::query()
                .with_count_where(User::posts, Post::votes.gt(10))
                .order_by(User::id)
                .get()
                .await?;
            let counts: Vec<_> = users.iter().map(|user| user.posts.count()).collect();
            assert_eq!(counts, [2, 0, 0]);
            assert!(!users[0].posts.is_loaded());

            users.load_where(User::posts, Post::votes.le(10)).await?;
            assert_eq!(titles(&users[0].posts), ["One"]);
            assert_eq!(titles(&users[1].posts), ["Four"]);
            assert!(users[2].posts.is_empty());

            users[0].load_where(User::posts, Post::votes.eq(30)).await?;
            assert_eq!(titles(&users[0].posts), ["Two"]);

            Ok(())
        })
        .await
}

#[tokio::test]
async fn a_limit_in_a_constrained_eager_load_applies_to_each_parent() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            db::table("posts")
                .insert(db::values! { user_id: 2, title: "Five", votes: 50 })
                .await?;
            let users = User::query()
                .with(User::posts.query(|posts| posts.filter(Post::votes.ge(10)).order_by(Post::votes.desc()).limit(2)))
                .order_by(User::id)
                .get()
                .await?;
            let posts: Vec<Vec<&str>> = users.iter().map(|user| titles(&user.posts)).collect();
            assert_eq!(posts, [vec!["Two", "Three"], vec!["Five"], vec![]]);

            let users = User::query()
                .with(User::posts.query(|posts| posts.order_by(Post::id).offset(1).limit(1)))
                .order_by(User::id)
                .get()
                .await?;
            let posts: Vec<Vec<&str>> = users.iter().map(|user| titles(&user.posts)).collect();
            assert_eq!(posts, [vec!["Two"], vec!["Five"], vec![]]);

            Ok(())
        })
        .await
}

#[tokio::test]
async fn a_limit_in_a_distinct_eager_load_counts_each_joined_model_once() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let commented =
                || User::posts.query(|posts| posts.join("comments", Comment::post_id.eq(Post::id)).distinct());

            let user = User::query()
                .with(commented().query(|posts| posts.order_by(Post::votes.desc()).limit(2)))
                .find_or_fail(1)
                .await?;
            assert_eq!(titles(&user.posts), ["Two", "One"]);

            let user = User::query()
                .with(commented().query(|posts| posts.order_by(Comment::id.asc()).limit(2)))
                .find_or_fail(1)
                .await?;
            assert_eq!(
                titles(&user.posts),
                ["One", "Two"],
                "each post takes its first comment's place"
            );

            let user = User::query()
                .with(commented().query(|posts| posts.offset(1).limit(1)))
                .find_or_fail(1)
                .await?;
            assert_eq!(titles(&user.posts), ["Two"]);

            let user = User::query()
                .with(commented().query(|posts| posts.order_by(db::random()).limit(2)))
                .find_or_fail(1)
                .await?;
            let mut shuffled = titles(&user.posts);
            shuffled.sort_unstable();
            assert_eq!(shuffled, ["One", "Two"]);

            Ok(())
        })
        .await
}

#[tokio::test]
async fn a_limited_load_keeps_its_nested_relations() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let user = User::query()
                .with(
                    User::posts
                        .with(Post::comments)
                        .query(|posts| posts.order_by(Post::id).limit(1)),
                )
                .find_or_fail(1)
                .await?;
            let bodies: Vec<&str> = user.posts[0]
                .comments
                .iter()
                .map(|comment| comment.body.as_str())
                .collect();
            assert_eq!((titles(&user.posts), bodies), (vec!["One"], vec!["a", "b", "c"]));

            Ok(())
        })
        .await
}

#[tokio::test]
async fn a_relations_count_filters_and_orders_as_a_condition() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let prolific = User::query()
                .filter(User::posts.count().ge(2))
                .pluck(User::name)
                .await?;
            assert_eq!(prolific, ["Taylor"]);
            let quiet = User::query()
                .filter(User::posts.count().lt(1))
                .pluck(User::name)
                .await?;
            assert_eq!(quiet, ["James"]);

            let popular = User::query()
                .filter(User::posts.count_where(Post::votes.gt(15)).ge(2))
                .pluck(User::name)
                .await?;
            assert_eq!(popular, ["Taylor"], "Taylor's posts with 30 and 20 votes");
            let either = User::query()
                .filter(User::posts.count().eq(1) | User::name.eq("James"))
                .order_by(User::id)
                .pluck(User::name)
                .await?;
            assert_eq!(either, ["Abigail", "James"]);

            let discussed = User::query()
                .has_where(User::posts, Post::comments.count().ge(2))
                .pluck(User::name)
                .await?;
            assert_eq!(discussed, ["Taylor"], "only post One has 2 or more comments");
            let tagged = Post::query()
                .filter(Post::tags.count().between(1, 1))
                .pluck(Post::title)
                .await?;
            assert_eq!(tagged, ["Two"], "a `#[belongs_to_many]` counts its join rows");

            let busiest = User::query()
                .order_by(User::posts.count().desc())
                .pluck(User::name)
                .await?;
            assert_eq!(busiest, ["Taylor", "Abigail", "James"]);

            let parents = Category::query()
                .filter(Category::children.count().eq(1))
                .pluck(Category::name)
                .await?;
            assert_eq!(
                parents,
                ["Root"],
                "a self-relation's subquery reads its table under an alias"
            );

            Ok(())
        })
        .await
}

#[tokio::test]
async fn a_relations_sum_min_max_and_avg_filter_and_order() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let pluck_names = async |query: laravel::db::Builder<User>| query.pluck(User::name).await;

            assert_eq!(
                pluck_names(User::query().order_by(User::posts.sum(Post::votes))).await?,
                ["James", "Abigail", "Taylor"],
                "a user without posts sums to 0"
            );
            assert_eq!(
                pluck_names(User::query().filter(User::posts.sum(Post::votes).lt(5))).await?,
                ["James"]
            );
            assert_eq!(
                pluck_names(User::query().filter(User::posts.sum(Post::votes).eq(60))).await?,
                ["Taylor"]
            );

            let posted = || User::query().has(User::posts);
            assert_eq!(
                pluck_names(posted().order_by(User::posts.max(Post::votes).desc())).await?,
                ["Taylor", "Abigail"]
            );
            assert_eq!(
                pluck_names(posted().order_by(User::posts.min(Post::title).asc())).await?,
                ["Abigail", "Taylor"]
            );
            assert_eq!(
                pluck_names(posted().order_by(User::posts.avg(Post::votes))).await?,
                ["Abigail", "Taylor"]
            );
            assert_eq!(
                pluck_names(User::query().filter(User::posts.min(Post::votes).le(5))).await?,
                ["Abigail"]
            );
            assert_eq!(
                pluck_names(User::query().filter(User::posts.min(Post::title).eq("One"))).await?,
                ["Taylor"]
            );
            assert_eq!(
                pluck_names(User::query().filter(User::posts.avg(Post::votes).between(19.5, 20.5))).await?,
                ["Taylor"]
            );

            let parents = Category::query()
                .filter(Category::children.max(Category::name).eq("Child"))
                .pluck(Category::name)
                .await?;
            assert_eq!(
                parents,
                ["Root"],
                "a self-relation aggregates its children's column, not the parent's"
            );

            Ok(())
        })
        .await
}

#[tokio::test]
async fn with_sum_max_min_avg_and_exists_put_each_value_in_the_relation_field() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let users = User::query()
                .with_sum(User::posts, Post::votes)
                .with_max(User::posts, Post::votes)
                .with_min(User::posts, Post::title)
                .with_avg(User::posts, Post::votes)
                .with_exists((User::posts, User::profile))
                .order_by(User::id)
                .get()
                .await?;
            let values: Vec<_> = users
                .iter()
                .map(|user| {
                    (
                        user.posts.sum(Post::votes),
                        user.posts.max(Post::votes),
                        user.posts.min(Post::title),
                        user.posts.avg(Post::votes),
                        user.posts.exists(),
                        user.profile.exists(),
                    )
                })
                .collect();
            assert_eq!(
                values,
                [
                    (60, Some(30), Some("One".to_owned()), Some(20.0), true, false),
                    (5, Some(5), Some("Four".to_owned()), Some(5.0), true, true),
                    (0, None, None, None, false, false),
                ]
            );
            assert!(!users[0].posts.is_loaded());

            let users = User::query()
                .with_sum(User::posts.query(|posts| posts.filter(Post::votes.gt(15))), Post::votes)
                .with_count(User::posts)
                .order_by(User::id)
                .get()
                .await?;
            let sums: Vec<(i64, u64)> = users
                .iter()
                .map(|user| (user.posts.sum(Post::votes), user.posts.count()))
                .collect();
            assert_eq!(sums, [(50, 3), (0, 1), (0, 0)], "the clauses apply to the sum only");

            let posts = Post::query()
                .with_exists(Post::tags)
                .with_max(Post::tags, Tag::name)
                .order_by(Post::id)
                .get()
                .await?;
            let tags: Vec<(bool, Option<String>)> = posts
                .iter()
                .map(|post| (post.tags.exists(), post.tags.max(Tag::name)))
                .collect();
            assert_eq!(
                tags,
                [
                    (true, Some("rust".to_owned())),
                    (true, Some("php".to_owned())),
                    (false, None),
                    (false, None)
                ]
            );

            Ok(())
        })
        .await
}

#[tokio::test]
async fn aggregates_of_a_distinct_relation_query_read_each_joined_model_once() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            db::table("posts")
                .insert(db::values! { user_id: 1, title: "Five", votes: 10 })
                .await?;
            db::table("comments")
                .insert(db::values! { post_id: 5, body: "e" })
                .await?;
            let commented =
                || User::posts.query(|posts| posts.join("comments", Comment::post_id.eq(Post::id)).distinct());

            let mut users = User::query()
                .with_count(commented())
                .with_sum(commented(), Post::votes)
                .order_by(User::id)
                .get()
                .await?;
            users.load_avg(commented(), Post::votes).await?;
            let values: Vec<(u64, i64, Option<f64>)> = users
                .iter()
                .map(|user| {
                    (
                        user.posts.count(),
                        user.posts.sum(Post::votes),
                        user.posts.avg(Post::votes),
                    )
                })
                .collect();
            assert_eq!(
                values,
                [(3, 50, Some(50.0 / 3.0)), (0, 0, None), (0, 0, None)],
                "two posts with the same votes both count"
            );

            Ok(())
        })
        .await
}

#[tokio::test]
async fn with_exists_max_and_min_use_correlated_subqueries_without_grouping_primary_key() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let (users, sql) = statements(async || {
                User::query()
                    .with_exists(User::posts)
                    .with_max(User::posts, Post::votes)
                    .with_min(User::posts, Post::title)
                    .with_min(User::posts, Post::editor_id)
                    .order_by(User::id)
                    .get()
                    .await
            })
            .await?;

            let values: Vec<_> = users
                .iter()
                .map(|user| {
                    (
                        user.posts.exists(),
                        user.posts.max(Post::votes),
                        user.posts.min(Post::title),
                        user.posts.min(Post::editor_id),
                    )
                })
                .collect();
            assert_eq!(
                values,
                [
                    (true, Some(30), Some("One".to_owned()), Some(2)),
                    (true, Some(5), Some("Four".to_owned()), None),
                    (false, None, None, None),
                ]
            );
            assert_eq!(
                sql.len(),
                1,
                "with_exists/max/min inline into the main select: {sql:#?}"
            );
            assert!(sql[0].contains("exists (") && !sql[0].contains("group by"), "{sql:#?}");

            // `first`, `sole`, and `cursor_paginate` also inline the aggregates into one query...
            let (first_user, sql) = statements(async || {
                User::query()
                    .with_exists(User::posts)
                    .with_max(User::posts, Post::votes)
                    .order_by(User::id)
                    .first()
                    .await
            })
            .await?;
            let first_user = first_user.expect("first user");
            assert_eq!(
                (first_user.posts.exists(), first_user.posts.max(Post::votes)),
                (true, Some(30))
            );
            assert_eq!(sql.len(), 1, "first() inlines aggregates: {sql:#?}");

            let (sole_user, sql) = statements(async || {
                User::query()
                    .filter(User::id.eq(2))
                    .with_exists(User::posts)
                    .with_min(User::posts, Post::title)
                    .sole()
                    .await
            })
            .await?;
            assert_eq!(
                (sole_user.posts.exists(), sole_user.posts.min(Post::title)),
                (true, Some("Four".to_owned()))
            );
            assert_eq!(sql.len(), 1, "sole() inlines aggregates: {sql:#?}");

            let (page, sql) = statements(async || {
                User::query()
                    .with_exists(User::posts)
                    .with_max(User::posts, Post::votes)
                    .order_by(User::id)
                    .cursor_paginate(2)
                    .await
            })
            .await?;
            let page_values: Vec<_> = page
                .items()
                .iter()
                .map(|user| (user.posts.exists(), user.posts.max(Post::votes)))
                .collect();
            assert_eq!(page_values, [(true, Some(30)), (true, Some(5))]);
            assert_eq!(sql.len(), 1, "cursor_paginate() inlines aggregates: {sql:#?}");

            // `distinct` and `load_*` fall back to the correlated follow-up query without grouping PK...
            let (distinct_users, sql) = statements(async || {
                User::query()
                    .distinct()
                    .with_exists(User::posts)
                    .order_by(User::id)
                    .get()
                    .await
            })
            .await?;
            assert_eq!(
                distinct_users
                    .iter()
                    .map(|user| user.posts.exists())
                    .collect::<Vec<_>>(),
                [true, true, false]
            );
            assert_eq!(
                sql.len(),
                2,
                "distinct parent query falls back to follow-up aggregate: {sql:#?}"
            );
            assert!(
                sql[1].contains("from `users`") && !sql[1].contains("group by"),
                "{sql:#?}"
            );

            let mut loaded_users = User::query().order_by(User::id).get().await?;
            let (_, sql) = statements(async || {
                loaded_users.load_exists(User::posts).await?;
                loaded_users.load_max(User::posts, Post::votes).await
            })
            .await?;
            assert_eq!(
                loaded_users
                    .iter()
                    .map(|user| (user.posts.exists(), user.posts.max(Post::votes)))
                    .collect::<Vec<_>>(),
                [(true, Some(30)), (true, Some(5)), (false, None)]
            );
            assert_eq!(sql.len(), 2, "{sql:#?}");
            assert!(
                sql.iter()
                    .all(|statement| statement.contains("from `users`") && !statement.contains("group by")),
                "{sql:#?}"
            );

            #[model(table = "posts")]
            struct AuthorPost {
                pub id: i64,
                pub user_id: i64,
                #[has_many(foreign_key = "user_id", local_key = "user_id")]
                pub sibling_posts: HasMany<Post>,
            }
            let (siblings, sql) = statements(async || {
                AuthorPost::query()
                    .with_exists(AuthorPost::sibling_posts)
                    .with_max(AuthorPost::sibling_posts, Post::votes)
                    .order_by(AuthorPost::id)
                    .get()
                    .await
            })
            .await?;
            let sibling_values: Vec<_> = siblings
                .iter()
                .map(|post| (post.sibling_posts.exists(), post.sibling_posts.max(Post::votes)))
                .collect();
            assert_eq!(
                sibling_values,
                [(true, Some(30)), (true, Some(30)), (true, Some(30)), (true, Some(5))]
            );
            assert_eq!(sql.len(), 1, "non-key local_key inlines on plain select: {sql:#?}");

            let mut siblings = AuthorPost::query().order_by(AuthorPost::id).get().await?;
            let (_, sql) = statements(async || {
                siblings.load_exists(AuthorPost::sibling_posts).await?;
                siblings.load_max(AuthorPost::sibling_posts, Post::votes).await
            })
            .await?;
            assert_eq!(
                siblings
                    .iter()
                    .map(|post| (post.sibling_posts.exists(), post.sibling_posts.max(Post::votes)))
                    .collect::<Vec<_>>(),
                [(true, Some(30)), (true, Some(30)), (true, Some(30)), (true, Some(5))]
            );
            assert!(
                sql.iter()
                    .all(|statement| statement.contains("group by `posts`.`user_id`")),
                "a non-key local_key groups the parent rows in load_* to deduplicate them: {sql:#?}"
            );

            let (categories, sql) = statements(async || {
                Category::query()
                    .with_exists(Category::children)
                    .with_max(Category::children, Category::name)
                    .order_by(Category::id)
                    .get()
                    .await
            })
            .await?;
            let children: Vec<_> = categories
                .iter()
                .map(|category| (category.children.exists(), category.children.max(Category::name)))
                .collect();
            assert_eq!(
                children,
                [(true, Some("Child".to_owned())), (false, None), (false, None)]
            );
            assert_eq!(sql.len(), 1, "self-relation aggregates inline into 1 query: {sql:#?}");
            assert!(!sql[0].contains("group by"), "{sql:#?}");

            // Chaining a grouped aggregate followed by an inlineable aggregate on the same slot...
            // keeps last-call-wins semantics instead of letting the grouped query overwrite it...
            let (users, sql) = statements(async || {
                User::query()
                    .with_max(
                        User::posts.query(|posts| posts.group_by([Post::user_id]).filter(Post::votes.eq(10))),
                        Post::votes,
                    )
                    .with_max(User::posts, Post::votes)
                    .order_by(User::id)
                    .get()
                    .await
            })
            .await?;
            assert_eq!(
                users.iter().map(|user| user.posts.max(Post::votes)).collect::<Vec<_>>(),
                [Some(30), Some(5), None]
            );
            assert_eq!(
                sql.len(),
                1,
                "later aggregate replaces earlier duplicate slot: {sql:#?}"
            );

            // Single-model load_exists/load_max reads child rows directly without requiring the...
            // parent row to still exist in the parent table...
            let mut ghost = User::query().filter(User::id.eq(2)).sole().await?;
            db::table("users").filter(db::col("id").eq(2)).delete().await?;
            ghost.load_exists(User::posts).await?;
            ghost.load_max(User::posts, Post::votes).await?;
            assert_eq!((ghost.posts.exists(), ghost.posts.max(Post::votes)), (true, Some(5)));

            // Inlined aggregate aliases never collide with a model column named `laravel_aggregate_0`...
            db::default_connection()?
                .schema()
                .create("alias_parents", |table| {
                    table.id();
                    table.string("laravel_aggregate_0");
                })
                .await?;
            db::table("alias_parents")
                .insert([db::values! { "id": 1_i64, "laravel_aggregate_0": "tenant-a" }])
                .await?;
            #[model(table = "alias_parents")]
            struct AliasParent {
                pub id: i64,
                pub laravel_aggregate_0: String,
                #[has_many(foreign_key = "user_id")]
                pub posts: HasMany<Post>,
            }
            let parent = AliasParent::query().with_exists(AliasParent::posts).sole().await?;
            assert_eq!(parent.laravel_aggregate_0, "tenant-a");
            assert!(parent.posts.exists());

            Ok(())
        })
        .await
}

#[tokio::test]
async fn with_exists_and_with_max_keep_grouped_queries_when_correlation_would_regress() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let (posts, sql) = statements(async || {
                Post::query()
                    .with_exists(Post::editor)
                    .with_max(Post::user, User::id)
                    .order_by(Post::id)
                    .get()
                    .await
            })
            .await?;

            let values: Vec<_> = posts
                .iter()
                .map(|post| (post.editor.exists(), post.user.max(User::id)))
                .collect();
            assert_eq!(
                values,
                [(true, Some(1)), (false, Some(1)), (false, Some(1)), (false, Some(2))]
            );
            assert_eq!(sql.len(), 3, "{sql:#?}");
            assert!(
                sql[1..]
                    .iter()
                    .all(|statement| statement.contains("from `users`") && !statement.contains("from `posts`")),
                "belongs_to reads related rows by key: {sql:#?}"
            );

            let (posts, sql) = statements(async || {
                Post::query()
                    .with_exists(Post::tags)
                    .with_max(Post::tags, Tag::name)
                    .order_by(Post::id)
                    .get()
                    .await
            })
            .await?;
            let tags: Vec<_> = posts
                .iter()
                .map(|post| (post.tags.exists(), post.tags.max(Tag::name)))
                .collect();
            assert_eq!(
                tags,
                [
                    (true, Some("rust".to_owned())),
                    (true, Some("php".to_owned())),
                    (false, None),
                    (false, None),
                ]
            );
            assert_eq!(sql.len(), 2, "{sql:#?}");
            assert!(
                sql[0].contains("exists (") && !sql[0].contains("group by"),
                "belongs_to_many exists inlines so it stops at the first match: {sql:#?}"
            );
            assert!(
                sql[1].contains("group by `post_tag`.`post_id`"),
                "belongs_to_many max stays grouped instead of repeating the join per parent: {sql:#?}"
            );

            Ok(())
        })
        .await
}

#[tokio::test]
async fn load_count_and_its_relatives_compute_for_models_you_already_have() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let mut users = User::query().order_by(User::id).get().await?;
            users.load_count(User::posts).await?;
            users.load_sum(User::posts, Post::votes).await?;
            users.load_avg(User::posts, Post::votes).await?;
            users.load_exists(User::profile).await?;
            let values: Vec<(u64, i64, Option<f64>, bool)> = users
                .iter()
                .map(|user| {
                    (
                        user.posts.count(),
                        user.posts.sum(Post::votes),
                        user.posts.avg(Post::votes),
                        user.profile.exists(),
                    )
                })
                .collect();
            assert_eq!(
                values,
                [(3, 60, Some(20.0), false), (1, 5, Some(5.0), true), (0, 0, None, false)]
            );

            let mut post = Post::find_or_fail(1).await?;
            post.load_count((Post::comments, Post::tags)).await?;
            post.load_max(Post::comments, Comment::body).await?;
            post.load_min(Post::comments, Comment::body).await?;
            assert_eq!(
                (
                    post.comments.count(),
                    post.tags.count(),
                    post.comments.max(Comment::body),
                    post.comments.min(Comment::body),
                ),
                (3, 2, Some("c".to_owned()), Some("a".to_owned()))
            );

            let mut user = User::find_or_fail(1).await?;
            user.load(User::posts).await?;
            assert!(
                user.posts.exists(),
                "a loaded relation answers `exists` from its models"
            );

            user.posts.load_count(Post::comments).await?;
            let counts: Vec<(i64, u64)> = user.posts.iter().map(|post| (post.id, post.comments.count())).collect();
            assert_eq!(
                counts,
                [(1, 3), (2, 1), (3, 0)],
                "the loaded posts count their comments"
            );

            let mut post = Post::find_or_fail(2).await?;
            post.load(Post::user).await?;
            post.user.load_count(User::posts).await?;
            assert_eq!(post.user.posts.count(), 3, "a loaded parent counts its posts");

            Ok(())
        })
        .await
}

#[tokio::test]
async fn aggregates_of_join_row_columns_read_the_join_table() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            seed_roles().await?;
            let users = User::query()
                .with_max(User::roles, Membership::expires_at)
                .with_min(User::roles, Membership::created_at)
                .order_by(User::id)
                .get()
                .await?;
            let values: Vec<(Option<Timestamp>, Option<Timestamp>)> = users
                .iter()
                .map(|user| {
                    (
                        user.roles.max(Membership::expires_at),
                        user.roles.min(Membership::created_at),
                    )
                })
                .collect();
            assert_eq!(
                values,
                [
                    (Some(at("2026-12-01T00:00:00Z")), Some(at("2026-01-01T00:00:00Z"))),
                    (Some(at("2026-06-01T00:00:00Z")), Some(at("2026-03-01T00:00:00Z"))),
                    (None, None),
                ],
                "`created_at` is the join row's, not the role's"
            );

            let owners = User::query()
                .filter(User::roles.count_where(Membership::level.eq("owner")).ge(1))
                .pluck(User::name)
                .await?;
            assert_eq!(owners, ["Taylor"]);

            Ok(())
        })
        .await
}

#[tokio::test]
async fn aggregates_serialize_under_prefixed_keys_and_read_back() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let user = User::query()
                .with_count(User::posts)
                .with_exists(User::posts)
                .with_sum(User::posts, Post::votes)
                .with_max(User::posts, Post::title)
                .with_avg(User::posts, Post::votes)
                .find_or_fail(2)
                .await?;
            let json = serde_json::to_value(&user)?;
            assert_eq!(
                json,
                json!({
                    "id": 2,
                    "name": "Abigail",
                    "posts_count": 1,
                    "posts_exists": true,
                    "posts_sum_votes": 5,
                    "posts_max_title": "Four",
                    "posts_avg_votes": 5.0,
                })
            );
            let restored: User = serde_json::from_value(json)?;
            assert_eq!(
                (restored.posts.sum(Post::votes), restored.posts.max(Post::title)),
                (5, Some("Four".to_owned()))
            );
            assert_eq!(
                serde_json::to_value(user.without_relations())?,
                json!({ "id": 2, "name": "Abigail" })
            );

            let writer = Writer::query()
                .with_sum(Writer::blog_posts, Post::votes)
                .with_max(Writer::blog_posts, Post::editor_id)
                .find_or_fail(1)
                .await?;
            let json = serde_json::to_value(&writer)?;
            assert_eq!(
                json,
                json!({ "id": 1, "name": "Taylor", "blogPostsSumVotes": 60, "blogPostsMaxEditorId": 2 })
            );
            let restored: Writer = serde_json::from_value(json)?;
            assert_eq!(
                (
                    restored.blog_posts.sum(Post::votes),
                    restored.blog_posts.max(Post::editor_id)
                ),
                (60, Some(2))
            );

            Ok(())
        })
        .await
}

#[tokio::test]
async fn reading_a_value_the_query_didnt_compute_names_the_call_to_add() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let user = User::query().with_sum(User::posts, Post::votes).find_or_fail(1).await?;
            let panic = |read: &dyn Fn()| {
                let payload = std::panic::catch_unwind(std::panic::AssertUnwindSafe(read)).unwrap_err();
                payload.downcast_ref::<String>().cloned().unwrap()
            };
            assert_eq!(
                panic(&|| {
                    user.posts.max(Post::votes);
                }),
                "User::posts holds no max of `votes`; add `.with_max(User::posts, Post::votes)` to the query"
            );
            assert_eq!(
                panic(&|| {
                    user.posts.exists();
                }),
                "User::posts holds no `exists`; add `.with_exists(User::posts)` to the query"
            );

            Ok(())
        })
        .await
}

#[tokio::test]
async fn with_count_counts_related_rows_and_count_falls_back_to_loaded_models() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let posts = Post::query()
                .with_count(Post::comments)
                .with_count(Post::tags)
                .order_by(Post::id)
                .get()
                .await?;
            let counts: Vec<(u64, u64, bool)> = posts
                .iter()
                .map(|post| (post.comments.count(), post.tags.count(), post.comments.is_loaded()))
                .collect();
            assert_eq!(counts, [(3, 2, false), (1, 1, false), (0, 0, false), (0, 0, false)]);

            let categories = Category::query()
                .with_count(Category::parent)
                .order_by(Category::id)
                .get()
                .await?;
            let parents: Vec<u64> = categories.iter().map(|category| category.parent.count()).collect();
            assert_eq!(parents, [0, 1, 0]);

            let mut users = User::query().order_by(User::id).get().await?;
            users.load(User::posts).await?;
            assert_eq!(users[0].posts.count(), 3);
            let mut post = Post::find_or_fail(1).await?;
            assert!(!post.comments.is_loaded());
            assert_eq!(post.comments.try_loaded().map(<[_]>::len), None);
            post.load(Post::comments).await?;
            assert_eq!(post.comments.try_loaded().map(<[_]>::len), Some(3));

            Ok(())
        })
        .await
}

#[tokio::test]
async fn a_tuple_of_relations_loads_each_with_one_query_per_level() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let mut post = Post::find_or_fail(1).await?;
            let ((), sql) = statements(async || post.load((Post::user, Post::comments, Post::tags)).await).await?;
            assert_eq!(sql.len(), 3);
            assert_eq!(post.user.name, "Taylor");
            assert_eq!(post.comments.len(), 3);
            assert_eq!(post.tags.len(), 2);

            let mut users = User::query().order_by(User::id).get().await?;
            users.load((User::posts.with(Post::comments), User::profile)).await?;
            let comments: Vec<Vec<usize>> = users
                .iter()
                .map(|user| user.posts.iter().map(|post| post.comments.len()).collect())
                .collect();
            assert_eq!(comments, [vec![3, 1, 0], vec![0], vec![]]);
            assert_eq!(
                users[1].profile.as_ref().map(|profile| profile.bio.as_str()),
                Some("Hi")
            );

            let page = Post::query()
                .with((Post::user, Post::tags.query(|tags| tags.order_by(Tag::name))))
                .order_by(Post::id)
                .paginate(2)
                .await?;
            let loaded: Vec<(&str, Vec<&str>)> = page
                .items()
                .iter()
                .map(|post| {
                    (
                        post.user.name.as_str(),
                        post.tags.iter().map(|tag| tag.name.as_str()).collect(),
                    )
                })
                .collect();
            assert_eq!(loaded, [("Taylor", vec!["php", "rust"]), ("Taylor", vec!["php"])]);

            let posts = Post::query()
                .with_count((Post::comments, Post::tags))
                .order_by(Post::id)
                .get()
                .await?;
            let counts: Vec<(u64, u64)> = posts
                .iter()
                .map(|post| (post.comments.count(), post.tags.count()))
                .collect();
            assert_eq!(counts, [(3, 2), (1, 1), (0, 0), (0, 0)]);

            Ok(())
        })
        .await
}

#[tokio::test]
async fn load_missing_queries_only_the_models_that_dont_hold_the_relation() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let mut users = User::query().with_count(User::posts).order_by(User::id).get().await?;
            users[0].load(User::posts).await?;

            let ((), sql) = statements(async || {
                users
                    .load_missing(User::posts.query(|posts| posts.filter(Post::votes.lt(10))))
                    .await
            })
            .await?;
            assert_eq!(sql.len(), 1, "{sql:#?}");
            let loaded: Vec<(&str, Vec<&str>, u64)> = users
                .iter()
                .map(|user| (user.name.as_str(), titles(&user.posts), user.posts.count()))
                .collect();
            assert_eq!(
                loaded,
                [
                    ("Taylor", vec!["One", "Two", "Three"], 3),
                    ("Abigail", vec!["Four"], 1),
                    ("James", vec![], 0),
                ]
            );

            Ok(())
        })
        .await
}

#[tokio::test]
async fn load_missing_loads_each_nested_level_into_the_models_that_dont_hold_it() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let only_a = User::posts.with(Post::comments.query(|comments| comments.filter(Comment::body.eq("a"))));
            let mut users = User::query().with(only_a).filter(User::id.eq(1)).get().await?;
            users.extend(User::query().with(User::posts).filter(User::id.eq(1)).get().await?);
            users.extend(User::query().filter(User::id.eq(2)).get().await?);
            users.extend(User::query().with(User::posts).filter(User::id.eq(3)).get().await?);

            let ((), sql) = statements(async || users.load_missing(User::posts.with(Post::comments)).await).await?;
            assert_eq!(
                sql.len(),
                2,
                "Abigail's posts, then the comments of every post that lacks them: {sql:#?}"
            );
            let comments: Vec<(&str, Vec<Vec<&str>>)> = users
                .iter()
                .map(|user| {
                    let bodies = user
                        .posts
                        .iter()
                        .map(|post| post.comments.iter().map(|comment| comment.body.as_str()).collect())
                        .collect();
                    (user.name.as_str(), bodies)
                })
                .collect();
            assert_eq!(
                comments,
                [
                    ("Taylor", vec![vec!["a"], vec![], vec![]]),
                    ("Taylor", vec![vec!["a", "b", "c"], vec!["d"], vec![]]),
                    ("Abigail", vec![vec![]]),
                    ("James", vec![]),
                ]
            );

            Ok(())
        })
        .await
}

#[tokio::test]
async fn load_missing_runs_no_query_when_every_model_holds_the_relation() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let counted_tags = || {
                User::posts
                    .with(Post::comments)
                    .query(|posts| posts.with_count(Post::tags))
            };
            let mut users = User::query().with(counted_tags()).get().await?;
            let ((), sql) = statements(async || users.load_missing(counted_tags()).await).await?;
            assert_eq!(sql, Vec::<String>::new());

            let mut posts = Post::query()
                .with((Post::user, Post::editor))
                .order_by(Post::id)
                .limit(2)
                .get()
                .await?;
            let ((), sql) = statements(async || posts[1].load_missing((Post::user, Post::editor)).await).await?;
            assert_eq!(sql, Vec::<String>::new());
            assert!(posts[1].editor.is_none());

            let mut post = Post::find_or_fail(1).await?;
            let ((), sql) = statements(async || post.load_missing(Post::editor).await).await?;
            assert_eq!(sql.len(), 1);
            assert_eq!(post.editor.as_ref().map(|editor| editor.name.as_str()), Some("Abigail"));

            Ok(())
        })
        .await
}

async fn posts_per_page(pages: BoxStream<'static, laravel::Result<Vec<User>>>) -> laravel::Result<Vec<Vec<usize>>> {
    pages
        .map_ok(|page| page.iter().map(|user| user.posts.len()).collect())
        .try_collect()
        .await
}

#[tokio::test]
async fn chunked_reads_load_relations_into_each_page() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let query = User::query().with(User::posts);

            assert_eq!(posts_per_page(query.chunk_by_id(2)).await?, [vec![3, 1], vec![0]]);

            let pages: Vec<Vec<User>> = query.clone().order_by(User::id).chunk(2).try_collect().await?;
            assert_eq!(pages[0][0].posts.len(), 3);

            let users: Vec<User> = query.lazy_by_id(2).try_collect().await?;
            let posts: Vec<usize> = users.iter().map(|user| user.posts.len()).collect();
            assert_eq!(posts, [3, 1, 0]);

            let pages: Vec<Vec<User>> = query.chunk_by_id_desc(2).try_collect().await?;
            let ids: Vec<Vec<i64>> = pages
                .iter()
                .map(|page| page.iter().map(|user| user.id).collect())
                .collect();
            assert_eq!(ids, [vec![3, 2], vec![1]]);
            assert_eq!(pages[1][0].posts.len(), 3);

            let users: Vec<User> = query
                .clone()
                .filter(User::id.lt(3))
                .lazy_by_id_desc(1)
                .try_collect()
                .await?;
            let posts: Vec<usize> = users.iter().map(|user| user.posts.len()).collect();
            assert_eq!(posts, [1, 3]);

            let error = query.cursor().try_collect::<Vec<User>>().await.unwrap_err();
            assert!(error.to_string().contains("lazy_by_id"), "{error}");

            Ok(())
        })
        .await
}

#[tokio::test]
async fn has_has_where_and_doesnt_have_filter_by_related_rows() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let by_id = |query: db::Builder<User>| query.order_by(User::id);
            assert_eq!(
                names(&by_id(User::query().has(User::posts)).get().await?),
                ["Taylor", "Abigail"]
            );
            assert_eq!(names(&User::query().doesnt_have(User::posts).get().await?), ["James"]);
            assert_eq!(
                names(&User::query().has_where(User::posts, Post::votes.ge(30)).get().await?),
                ["Taylor"]
            );
            assert_eq!(
                names(
                    &by_id(User::query().has_where(User::posts, Post::comments.exists()))
                        .get()
                        .await?
                ),
                ["Taylor"]
            );
            assert_eq!(
                names(
                    &by_id(User::query().filter(User::profile.exists() | User::name.eq("James")))
                        .get()
                        .await?
                ),
                ["Abigail", "James"]
            );
            let popular_or_james = User::posts.exists_where(Post::votes.ge(30)) | User::name.eq("James");
            assert_eq!(
                names(&by_id(User::query().filter(popular_or_james)).get().await?),
                ["Taylor", "James"]
            );
            let tagged = Post::query()
                .has(Post::tags)
                .order_by(Post::id)
                .pluck(Post::title)
                .await?;
            assert_eq!(tagged, ["One", "Two"]);

            let parents = Category::query().has(Category::children).pluck(Category::name).await?;
            assert_eq!(parents, ["Root"], "a self relation compares with the outer row");
            let name = Category::name;
            let parents = Category::query()
                .has_where(Category::children, db::raw!("{name} = 'Child'"))
                .pluck(Category::name)
                .await?;
            assert_eq!(parents, ["Root"], "a column captured in raw SQL reads the related row");
            let leaves = Category::query()
                .doesnt_have(Category::children)
                .order_by(Category::id)
                .pluck(Category::name)
                .await?;
            assert_eq!(leaves, ["Child", "Lonely"]);
            let child = Category::query().with(Category::parent).find_or_fail(2).await?;
            assert_eq!(child.parent.as_ref().map(|parent| parent.name.as_str()), Some("Root"));

            Ok(())
        })
        .await
}

#[tokio::test]
async fn a_relation_query_keeps_its_constraint_around_an_or() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let abigail = User::find_or_fail(2).await?;
            let query = abigail.posts().filter(Post::votes.gt(100) | Post::title.eq("One"));
            assert_eq!(query.count().await?, 0, "Taylor's post `One` stays out");

            let taylor = User::find_or_fail(1).await?;
            let popular = taylor
                .posts()
                .filter(Post::votes.ge(20))
                .order_by(Post::votes.desc())
                .get()
                .await?;
            assert_eq!(titles(&popular), ["Two", "Three"]);
            assert_eq!(taylor.posts().count().await?, 3);
            assert_eq!(taylor.posts().filter(Post::votes.lt(15)).delete().await?, 1);
            assert_eq!(Post::query().count().await?, 3);

            Ok(())
        })
        .await
}

#[tokio::test]
async fn creating_through_a_relation_sets_the_foreign_key() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let james = User::find_or_fail(3).await?;
            let post = create!(james.posts() { ..NewPost { title: "Hello".into() } }).await?;
            assert_eq!(
                (post.id, post.user_id, post.title.as_str(), post.votes),
                (5, 3, "Hello", 0)
            );

            let comments = create!([post.comments() { body: "x" }, post.comments() { body: "y" }]).await?;
            let created: Vec<(i64, &str)> = comments
                .iter()
                .map(|comment| (comment.post_id, comment.body.as_str()))
                .collect();
            assert_eq!(created, [(5, "x"), (5, "y")]);
            assert_eq!(post.comments().count().await?, 2);

            let tag = create!(post.tags() { name: "new" }).await?;
            let tags = post
                .tags()
                .create_many([Tag::create().name("x"), Tag::create().name("y")])
                .await?;
            let linked = post.tags().query().order_by(Tag::id).pluck(Tag::name).await?;
            assert_eq!((tag.id, tags.len()), (4, 2));
            assert_eq!(
                linked,
                ["new", "x", "y"],
                "creating through a join table attaches the new rows"
            );

            Ok(())
        })
        .await
}

#[tokio::test]
async fn a_nested_create_makes_parents_first_and_children_after() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let jess = create!(User {
                name: "Jess",
                profile: Profile { bio: "Hi" },
                posts: [
                    Post {
                        title: "One",
                        tags: [Tag { name: "rust" }]
                    },
                    Post { title: "Two" }
                ],
            })
            .await?;
            assert_eq!(jess.profile.as_ref().map(|profile| profile.bio.as_str()), Some("Hi"));
            assert_eq!(titles(&jess.posts), ["One", "Two"]);
            assert_eq!(jess.posts[0].tags.len(), 1, "the created user holds what it wrote");
            assert!(!jess.posts[1].tags.is_loaded());

            let mut posts = jess.posts().order_by(Post::id).get().await?;
            posts.load(Post::tags).await?;
            let titles: Vec<(&str, Vec<&str>)> = posts
                .iter()
                .map(|post| {
                    (
                        post.title.as_str(),
                        post.tags.iter().map(|tag| tag.name.as_str()).collect(),
                    )
                })
                .collect();
            assert_eq!(titles, [("One", vec!["rust"]), ("Two", vec![])]);
            assert_eq!(jess.profile().value(Profile::bio).await?.as_deref(), Some("Hi"));

            let post = create!(Post {
                title: "Hi",
                user: User { name: "Dries" }
            })
            .await?;
            let author = post.user().sole().await?;
            assert_eq!((author.name.as_str(), post.user_id), ("Dries", author.id));
            assert_eq!(post.user.name, "Dries");

            let taylor = User::find_or_fail(1).await?;
            let post = create!(Post {
                title: "Hey",
                user: &taylor
            })
            .await?;
            assert_eq!(post.user.name, "Taylor", "a parent passed by reference is held too");

            Ok(())
        })
        .await
}

#[tokio::test]
async fn a_replaced_parent_isnt_created() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let taylor = User::find_or_fail(1).await?;

            let post = Post::create()
                .title("Hi")
                .user(User::create().name("Ghost"))
                .user(&taylor)
                .await?;
            let comment = post.comments().create().body("First").await?;

            assert_eq!(post.user_id, taylor.id);
            assert_eq!(comment.post_id, post.id);
            assert_eq!(User::query().filter(User::name.eq("Ghost")).count().await?, 0);

            Ok(())
        })
        .await
}

#[tokio::test]
async fn a_nested_create_rolls_back_every_row_when_a_child_fails() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let counts = async || {
                Ok::<_, laravel::Error>((
                    User::query().count().await?,
                    Post::query().count().await?,
                    Comment::query().count().await?,
                ))
            };
            let before = counts().await?;

            let error = create!(User {
                name: "Jess",
                posts: [
                    Post {
                        title: "One",
                        comments: [Comment { body: "Kept?" }]
                    },
                    Post {
                        title: "Two",
                        comments: [Comment {}]
                    },
                ],
            })
            .await
            .unwrap_err();
            assert_eq!(error.to_string(), "can't create a `Comment` without `body`");
            assert_eq!(
                counts().await?,
                before,
                "the user, both posts, and the first comment roll back"
            );

            Ok(())
        })
        .await
}

#[tokio::test]
async fn a_batch_creates_every_row_or_none() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let james = User::find_or_fail(3).await?;

            let error = create!([james.posts() { title: "One" }, james.posts() {}])
                .await
                .unwrap_err();
            assert_eq!(error.to_string(), "can't create a `Post` without `title`");
            assert_eq!(james.posts().count().await?, 0, "the first post rolls back");

            let posts = create!([
                Post {
                    title: "One",
                    user: &james
                },
                Post {
                    title: "Two",
                    user: &james
                }
            ])
            .await?;
            let titles: Vec<&str> = posts.iter().map(|post| post.title.as_str()).collect();
            assert_eq!(titles, ["One", "Two"]);
            assert_eq!(james.posts().count().await?, 2);

            Ok(())
        })
        .await
}

#[tokio::test]
async fn a_nested_create_inside_a_transaction_uses_a_savepoint() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let users = User::query().count().await?;

            db::transaction(async |_| {
                create!(User {
                    name: "Jess",
                    posts: [Post { title: "Jess's post" }]
                })
                .await?;
                let failed = create!(User {
                    name: "Nuno",
                    posts: [Post { title: "Nuno's post" }, Post {}]
                })
                .await;
                assert!(failed.is_err());
                Ok(())
            })
            .await?;
            let names = User::query().order_by(User::id).pluck(User::name).await?;
            assert_eq!(names.len(), users as usize + 1);
            assert_eq!(
                names.last().map(String::as_str),
                Some("Jess"),
                "only the failed create rolls back"
            );
            assert_eq!(Post::query().filter(Post::title.eq("Jess's post")).count().await?, 1);
            assert_eq!(Post::query().filter(Post::title.eq("Nuno's post")).count().await?, 0);

            let rolled_back = db::transaction(async |_| {
                create!(User {
                    name: "Dries",
                    posts: [Post { title: "Dries's post" }]
                })
                .await?;
                Err::<(), _>(laravel::abort_with(409, "Rolled back."))
            })
            .await;
            assert!(rolled_back.is_err());
            assert_eq!(User::query().filter(User::name.eq("Dries")).count().await?, 0);
            assert_eq!(Post::query().filter(Post::title.eq("Dries's post")).count().await?, 0);

            Ok(())
        })
        .await
}

#[tokio::test]
async fn join_table_writes_attach_detach_sync_and_toggle() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let post = Post::find_or_fail(3).await?;
            let tags = async || post.tags().query().order_by(Tag::id).pluck(Tag::id).await;

            post.tags().attach([1, 3]).await?;
            assert_eq!(tags().await?, [1, 3]);
            assert_eq!(post.tags().detach([3, 2]).await?, 1);
            assert_eq!(tags().await?, [1]);

            let changes = post.tags().sync([2, 3, 2]).await?;
            assert_eq!(
                changes,
                SyncChanges {
                    attached: vec![2, 3],
                    detached: vec![1],
                    updated: vec![],
                }
            );
            assert_eq!(tags().await?, [2, 3]);
            let unchanged = post.tags().sync([3, 2]).await?;
            assert_eq!(unchanged, SyncChanges::default());

            let toggled = post.tags().toggle([1, 3]).await?;
            assert_eq!(
                toggled,
                SyncChanges {
                    attached: vec![1],
                    detached: vec![3],
                    updated: vec![],
                }
            );
            assert_eq!(tags().await?, [1, 2]);
            assert_eq!(post.tags().count().await?, 2);

            assert_eq!(post.tags().update_join_row(2, db::values! { pinned: true }).await?, 1);
            let pinned: Vec<i64> = db::table("post_tag")
                .filter(db::col("pinned").eq(true))
                .pluck("tag_id")
                .await?;
            assert_eq!(pinned, [2]);
            let others = Post::find_or_fail(1)
                .await?
                .tags()
                .query()
                .order_by(Tag::id)
                .pluck(Tag::id)
                .await?;
            assert_eq!(others, [1, 2], "another post's join rows stay");

            Ok(())
        })
        .await
}

#[tokio::test]
async fn join_table_writes_take_pairs_of_related_models_and_join_row_values() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let post = Post::find_or_fail(3).await?;
            let pinned = async || -> laravel::Result<Vec<(i64, bool)>> {
                let rows: Vec<(i64, bool)> = db::table("post_tag")
                    .filter(db::col("post_id").eq(3))
                    .order_by("tag_id")
                    .select(["tag_id", "pinned"])
                    .get()
                    .await?;
                Ok(rows)
            };

            post.tags()
                .attach([(1, db::values! { pinned: true }), (2, db::values! { pinned: false })])
                .await?;
            post.tags().attach(3).await?;
            assert_eq!(pinned().await?, [(1, true), (2, false), (3, false)]);

            let changes = post.tags().sync(([1, 2], db::values! { pinned: true })).await?;
            assert_eq!(
                changes,
                SyncChanges {
                    attached: vec![],
                    detached: vec![3],
                    updated: vec![1, 2],
                }
            );
            assert_eq!(pinned().await?, [(1, true), (2, true)]);

            let toggled = post
                .tags()
                .toggle([(2, db::values! { pinned: false }), (3, db::values! { pinned: true })])
                .await?;
            assert_eq!((toggled.attached, toggled.detached), (vec![3], vec![2]));
            assert_eq!(pinned().await?, [(1, true), (3, true)]);

            let changes = post
                .tags()
                .attach_missing([
                    (2, db::values! { pinned: false }),
                    (3, db::values! { pinned: false }),
                    (2, db::values! { pinned: true }),
                ])
                .await?;
            assert_eq!(
                changes,
                SyncChanges {
                    attached: vec![2],
                    detached: vec![],
                    updated: vec![3],
                }
            );
            assert_eq!(post.tags().attach_missing([2, 3]).await?, SyncChanges::default());
            assert_eq!(pinned().await?, [(1, true), (2, true), (3, false)]);

            Ok(())
        })
        .await
}

#[tokio::test]
async fn join_table_writes_take_models_or_keys_alone_or_in_lists() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let post = Post::find_or_fail(3).await?;
            let linked = async || post.tags().query().order_by(Tag::id).pluck(Tag::id).await;
            let all = Tag::query().order_by(Tag::id).get().await?;
            let (rust, php, go) = (&all[0], &all[1], &all[2]);

            post.tags().attach([php, go]).await?;
            post.tags().attach(rust).await?;
            assert_eq!(linked().await?, [1, 2, 3]);
            assert_eq!(post.tags().detach(go.id).await?, 1);
            assert_eq!(post.tags().detach(&[1, 2]).await?, 2);
            assert_eq!(linked().await?, Vec::<i64>::new());

            let synced = post.tags().sync(&all).await?;
            assert_eq!(synced.attached, [1, 2, 3]);
            let toggled = post.tags().toggle(vec![php.clone()]).await?;
            assert_eq!((toggled.attached, toggled.detached), (vec![], vec![2]));

            let pinned = vec![1, 3];
            let values = || db::values! { pinned: true };
            assert_eq!(post.tags().update_join_row(&pinned, values()).await?, 2);
            assert_eq!(post.tags().update_join_row(go.clone(), values()).await?, 1);
            let pinned: Vec<i64> = db::table("post_tag")
                .filter(db::col("post_id").eq(3) & db::col("pinned").eq(true))
                .order_by("tag_id")
                .pluck("tag_id")
                .await?;
            assert_eq!(pinned, [1, 3]);
            assert_eq!(post.tags().detach(&all[..]).await?, 2);

            Ok(())
        })
        .await
}

#[tokio::test]
#[should_panic(expected = "Post::comments isn't loaded; add `.with(Post::comments)` to the query")]
async fn reading_an_unloaded_relation_panics_with_the_call_that_loads_it() {
    app()
        .scope(async || {
            seed().await?;
            let post = Post::find_or_fail(1).await?;
            let _ = post.comments.len();
            Ok::<_, laravel::Error>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn a_required_relation_with_no_row_fails_to_load_at_the_query() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            db::table("posts")
                .insert(db::values! { user_id: 99, title: "Lost" })
                .await?;
            let error = Post::query().with(Post::user).get().await.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("Post::user found no `User`; declare the field `BelongsTo<Option<User>>`"),
                "{error}"
            );
            assert_eq!(error.location().map(|location| location.file()), Some(file!()));

            Ok(())
        })
        .await
}

#[tokio::test]
async fn serialization_writes_loaded_relations_and_counts() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let user = User::find_or_fail(2).await?;
            assert_eq!(serde_json::to_value(&user)?, json!({ "id": 2, "name": "Abigail" }));

            let user = User::query()
                .with(User::posts)
                .with(User::profile)
                .find_or_fail(2)
                .await?;
            assert_eq!(
                serde_json::to_value(&user)?,
                json!({
                    "id": 2,
                    "name": "Abigail",
                    "posts": [{ "id": 4, "user_id": 2, "editor_id": null, "title": "Four", "votes": 5 }],
                    "profile": { "id": 1, "user_id": 2, "bio": "Hi" },
                })
            );
            assert_eq!(
                serde_json::to_value(user.without_relations())?,
                json!({ "id": 2, "name": "Abigail" })
            );
            assert_eq!(user.posts.len(), 1);

            let user = User::query()
                .with_count(User::posts)
                .with_count(User::profile)
                .find_or_fail(1)
                .await?;
            let counted = serde_json::to_value(&user)?;
            assert_eq!(
                counted,
                json!({ "id": 1, "name": "Taylor", "posts_count": 3, "profile_count": 0 })
            );
            assert_eq!(
                serde_json::to_value(user.without_relations())?,
                json!({ "id": 1, "name": "Taylor" })
            );

            let post = Post::query()
                .with_count(Post::user)
                .with_count(Post::editor)
                .with_count(Post::tags)
                .find_or_fail(2)
                .await?;
            assert_eq!(
                serde_json::to_value(&post)?,
                json!({
                    "id": 2,
                    "user_id": 1,
                    "editor_id": null,
                    "title": "Two",
                    "votes": 30,
                    "user_count": 1,
                    "editor_count": 0,
                    "tags_count": 1,
                })
            );

            let user = User::query()
                .with(User::posts)
                .with_count(User::posts)
                .find_or_fail(2)
                .await?;
            let both = serde_json::to_value(&user)?;
            assert_eq!(
                both,
                json!({
                    "id": 2,
                    "name": "Abigail",
                    "posts": [{ "id": 4, "user_id": 2, "editor_id": null, "title": "Four", "votes": 5 }],
                    "posts_count": 1,
                })
            );

            let restored: User = serde_json::from_value(both.clone())?;
            assert_eq!(titles(&restored.posts), ["Four"]);
            assert_eq!(restored.posts.count(), 1);
            assert!(!restored.profile.is_loaded());
            assert_eq!(serde_json::to_value(&restored)?, both);

            let restored: User = serde_json::from_value(counted.clone())?;
            assert!(!restored.posts.is_loaded());
            assert_eq!(restored.posts.count(), 3);
            assert_eq!(serde_json::to_value(&restored)?, counted);

            let james: User = serde_json::from_value(json!({ "id": 3, "name": "James" }))?;
            assert!(!james.posts.is_loaded());
            assert_eq!(serde_json::to_value(&james)?, json!({ "id": 3, "name": "James" }));

            Ok(())
        })
        .await
}

#[tokio::test]
async fn relations_whose_model_and_field_names_snake_case_alike_stay_apart() -> laravel::Result<()> {
    use similar_relation_names::{User, UserPost};

    app()
        .scope(async || {
            seed().await?;
            let user = User::query().with(User::post_tags).find_or_fail(2).await?;
            let post = UserPost::query().with(UserPost::tags).find_or_fail(1).await?;

            assert_eq!(titles(&user.post_tags), ["Four"]);
            let tags: Vec<i64> = post.tags.iter().map(|tag| tag.id).collect();
            assert_eq!(tags, [1, 2]);
            Ok(())
        })
        .await
}

#[tokio::test]
async fn relations_serialize_under_the_names_of_the_models_serde_rename_all() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let writer = Writer::query()
                .with(Writer::blog_posts.query(|posts| posts.filter(Post::title.eq("Four"))))
                .with_count(Writer::blog_posts)
                .find_or_fail(2)
                .await?;
            let serialized = serde_json::to_value(&writer)?;
            assert_eq!(
                serialized,
                json!({
                    "id": 2,
                    "name": "Abigail",
                    "blogPosts": [{ "id": 4, "user_id": 2, "editor_id": null, "title": "Four", "votes": 5 }],
                    "blogPostsCount": 1,
                })
            );

            let restored: Writer = serde_json::from_value(serialized)?;
            assert_eq!(
                (titles(&restored.blog_posts), restored.blog_posts.count()),
                (vec!["Four"], 1)
            );
            Ok(())
        })
        .await
}

#[tokio::test]
async fn updating_a_belongs_to_relation_replaces_the_loaded_model() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let abigail = User::find_or_fail(2).await?;
            let mut post = Post::query()
                .with(Post::user)
                .with(Post::editor)
                .find_or_fail(2)
                .await?;
            assert_eq!(post.user.name, "Taylor");

            update!(post {
                user: &abigail,
                editor: &abigail
            })
            .await?;

            assert_eq!(post.user_id, 2);
            assert_eq!(post.user.name, "Abigail");
            assert_eq!(post.editor.as_ref().map(|editor| editor.name.as_str()), Some("Abigail"));
            Ok(())
        })
        .await
}

#[tokio::test]
async fn refresh_reloads_the_relations_that_were_loaded() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            let mut user = User::query().with(User::posts).find_or_fail(2).await?;
            db::table("posts")
                .insert(db::values! { user_id: 2, title: "Five" })
                .await?;

            user.refresh().await?;

            assert_eq!(titles(&user.posts), ["Four", "Five"]);
            assert!(!user.profile.is_loaded());
            Ok(())
        })
        .await
}

fn at(time: &str) -> Timestamp {
    time.parse().unwrap()
}

/// The roles `admin` and `editor`. Taylor is admin for good and editor until December, and
/// Abigail is editor until June.
async fn seed_roles() -> laravel::Result<()> {
    let connection = db::default_connection()?;
    connection
        .schema()
        .create("roles", |table| {
            table.id();
            table.string("name");
            table.timestamp("created_at");
        })
        .await?;
    connection
        .schema()
        .create("role_user", |table| {
            table.id();
            table.big_integer("user_id");
            table.big_integer("role_id");
            table.string("level");
            table.timestamp("expires_at").nullable();
            table.timestamp("created_at");
            table.timestamp("updated_at");
        })
        .await?;

    db::table("roles")
        .insert([
            db::values! { name: "admin", created_at: at("2020-01-01T00:00:00Z") },
            db::values! { name: "editor", created_at: at("2020-01-02T00:00:00Z") },
        ])
        .await?;
    let joined = |user_id: i64, role_id: i64, level: &str, expires_at: Option<Timestamp>, created_at: &str| {
        db::values! {
            user_id: user_id,
            role_id: role_id,
            level: level,
            expires_at: expires_at,
            created_at: at(created_at),
            updated_at: at(created_at),
        }
    };
    db::table("role_user")
        .insert([
            joined(1, 1, "owner", None, "2026-01-01T00:00:00Z"),
            joined(1, 2, "member", Some(at("2026-12-01T00:00:00Z")), "2026-02-01T00:00:00Z"),
            joined(2, 2, "member", Some(at("2026-06-01T00:00:00Z")), "2026-03-01T00:00:00Z"),
        ])
        .await?;
    Ok(())
}

#[tokio::test]
async fn a_loaded_relation_holds_each_related_model_with_its_join_row() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            seed_roles().await?;
            let users = User::query()
                .with(User::roles.query(|roles| roles.order_by(Role::id)))
                .order_by(User::id)
                .get()
                .await?;

            let taylor: Vec<(&str, &str, Option<Timestamp>)> = users[0]
                .roles
                .iter()
                .map(|role| (role.name.as_str(), role.join.level.as_str(), role.join.expires_at))
                .collect();
            assert_eq!(
                taylor,
                [
                    ("admin", "owner", None),
                    ("editor", "member", Some(at("2026-12-01T00:00:00Z")))
                ]
            );
            assert_eq!(
                users[0].roles[0].created_at,
                at("2020-01-01T00:00:00Z"),
                "the role's own column"
            );
            assert_eq!(
                users[0].roles[0].join.created_at,
                at("2026-01-01T00:00:00Z"),
                "the join row's column"
            );
            assert_eq!(users[1].roles.len(), 1);
            assert!(users[2].roles.is_empty());

            let editor = Role::query()
                .with(Role::users.query(|users| users.order_by(User::id)))
                .find_or_fail(2)
                .await?;
            let members: Vec<(&str, Option<Timestamp>)> = editor
                .users
                .iter()
                .map(|user| (user.name.as_str(), user.join.expires_at))
                .collect();
            assert_eq!(
                members,
                [
                    ("Taylor", Some(at("2026-12-01T00:00:00Z"))),
                    ("Abigail", Some(at("2026-06-01T00:00:00Z")))
                ]
            );

            db::table("role_user")
                .insert(db::values! {
                    user_id: 2,
                    role_id: 2,
                    level: "guest",
                    created_at: at("2026-04-01T00:00:00Z"),
                    updated_at: at("2026-04-01T00:00:00Z"),
                })
                .await?;
            let mut abigail = User::find_or_fail(2).await?;
            abigail.load(User::roles).await?;
            let mut levels: Vec<&str> = abigail.roles.iter().map(|role| role.join.level.as_str()).collect();
            levels.sort_unstable();
            assert_eq!(levels, ["guest", "member"], "a role linked twice appears with each row");

            let mut users = User::query().order_by(User::id).get().await?;
            users.load_missing(User::roles.with(Role::users)).await?;
            let editor = users[0].roles.iter().find(|role| role.name == "editor").unwrap();
            assert_eq!(
                editor.users.len(),
                3,
                "nested loads reach the joined models, with Abigail twice"
            );

            Ok(())
        })
        .await
}

#[tokio::test]
async fn join_row_columns_filter_and_order_queries_that_join_the_table() -> laravel::Result<()> {
    let app = app();
    app.travel_to(at("2026-07-01T00:00:00Z"));

    app.scope(async || {
        seed().await?;
        seed_roles().await?;

        let current: Vec<String> = User::query()
            .has_where(User::roles, Membership::expires_at.gt(laravel::now()))
            .pluck(User::name)
            .await?;
        assert_eq!(current, ["Taylor"], "Abigail's role expired in June");

        let permanent: Vec<String> = User::query()
            .has_where(User::roles, Membership::expires_at.is_null())
            .pluck(User::name)
            .await?;
        assert_eq!(permanent, ["Taylor"]);

        let users = User::query()
            .with_count(User::roles.query(|roles| roles.filter(Membership::level.eq("member"))))
            .order_by(User::id)
            .get()
            .await?;
        let counts: Vec<u64> = users.iter().map(|user| user.roles.count()).collect();
        assert_eq!(counts, [1, 1, 0]);

        let taylor = User::query()
            .with(User::roles.query(|roles| roles.filter(Membership::level.eq("owner"))))
            .find_or_fail(1)
            .await?;
        let names: Vec<&str> = taylor.roles.iter().map(|role| role.name.as_str()).collect();
        assert_eq!(names, ["admin"]);

        let newest: Vec<String> = taylor
            .roles()
            .query()
            .order_by(Membership::created_at.desc())
            .pluck(Role::name)
            .await?;
        assert_eq!(newest, ["editor", "admin"]);

        let linked: Vec<Timestamp> = taylor
            .roles()
            .query()
            .oldest(Membership::created_at)
            .pluck(Membership::created_at)
            .await?;
        assert_eq!(
            linked,
            [at("2026-01-01T00:00:00Z"), at("2026-02-01T00:00:00Z")],
            "the join row's created_at, not the role's"
        );
        let until = taylor
            .roles()
            .query()
            .filter(Role::name.eq("editor"))
            .value(Membership::expires_at)
            .await?;
        assert_eq!(until, Some(Some(at("2026-12-01T00:00:00Z"))));

        Ok(())
    })
    .await
}

#[tokio::test]
async fn join_row_writes_set_its_timestamps_unless_the_values_do() -> laravel::Result<()> {
    let app = app();
    app.travel_to(at("2026-11-03T09:00:00Z"));

    app.scope(async || {
        seed().await?;
        seed_roles().await?;
        let james = User::find_or_fail(3).await?;
        let rows = async || -> laravel::Result<Vec<(i64, Membership)>> {
            let roles = james
                .roles()
                .joined()
                .query(|roles| roles.order_by(Role::id))
                .get()
                .await?;
            Ok(roles.into_iter().map(|role| (role.id, role.join)).collect())
        };

        let level = "member";
        james
            .roles()
            .attach((
                1,
                joined!(Membership {
                    level,
                    expires_at: laravel::now()
                }),
            ))
            .await?;
        let nine = at("2026-11-03T09:00:00Z");
        assert_eq!(
            rows().await?,
            [(
                1,
                Membership {
                    id: 4,
                    level: "member".into(),
                    expires_at: Some(nine),
                    created_at: nine,
                    updated_at: nine,
                }
            )]
        );

        app.travel_to(at("2026-11-03T10:00:00Z"));
        james
            .roles()
            .update_join_row(1, joined!(Membership { expires_at: None }))
            .await?;
        let (_, row) = &rows().await?[0];
        assert_eq!((row.expires_at, row.created_at), (None, nine));
        assert_eq!(row.updated_at, at("2026-11-03T10:00:00Z"));

        app.travel_to(at("2026-11-03T11:00:00Z"));
        let changes = james
            .roles()
            .sync([
                (1, joined!(Membership { level: "owner" })),
                (
                    2,
                    joined!(Membership {
                        level: "member",
                        created_at: at("2025-01-01T00:00:00Z")
                    }),
                ),
            ])
            .await?;
        assert_eq!((changes.attached, changes.updated), (vec![2], vec![1]));
        let rows = rows().await?;
        let eleven = at("2026-11-03T11:00:00Z");
        assert_eq!(
            (rows[0].1.level.as_str(), rows[0].1.created_at, rows[0].1.updated_at),
            ("owner", nine, eleven)
        );
        assert_eq!(
            (rows[1].1.created_at, rows[1].1.updated_at),
            (at("2025-01-01T00:00:00Z"), eleven),
            "a value for a timestamp stays"
        );

        Ok(())
    })
    .await
}

/// A `PATCH` of a membership, which sends only the fields that changed.
#[laravel::input(fills = Membership)]
#[validate(anyone)]
pub struct EditMembership {
    pub level: Sometimes<String>,
    pub expires_at: Sometimes<Option<Timestamp>>,
}

#[tokio::test]
async fn join_row_values_fill_from_a_form_and_build_in_steps() -> laravel::Result<()> {
    let app = app();
    app.travel_to(at("2026-11-03T09:00:00Z"));

    app.scope(async || {
        seed().await?;
        seed_roles().await?;
        let taylor = User::find_or_fail(1).await?;
        let row = async |role: i64| -> laravel::Result<Membership> {
            Ok(taylor.roles().joined().find_or_fail(role).await?.join)
        };

        let input = EditMembership {
            level: Sometimes::Missing,
            expires_at: Sometimes::Present(None),
        };
        let changed = taylor
            .roles()
            .update_join_row(2, joined!(Membership { ..input }))
            .await?;
        assert_eq!(changed, 1);
        let editor = row(2).await?;
        assert_eq!(
            (editor.level.as_str(), editor.expires_at, editor.updated_at),
            ("member", None, at("2026-11-03T09:00:00Z")),
            "a missing field keeps its column, and a null clears it"
        );

        let input = EditMembership {
            level: Sometimes::Present("guest".into()),
            expires_at: Sometimes::Missing,
        };
        taylor
            .roles()
            .update_join_row(
                2,
                joined!(Membership {
                    level: "owner",
                    ..&input
                }),
            )
            .await?;
        assert_eq!(
            row(2).await?.level,
            "owner",
            "a field before `..input` replaces its value"
        );

        app.travel_to(at("2026-11-03T10:00:00Z"));
        let untouched = EditMembership {
            level: Sometimes::Missing,
            expires_at: Sometimes::Missing,
        };
        let changed = taylor
            .roles()
            .update_join_row(2, joined!(Membership { ..untouched }))
            .await?;
        assert_eq!(changed, 0);
        assert_eq!(
            row(2).await?.updated_at,
            at("2026-11-03T09:00:00Z"),
            "values that set no column write nothing"
        );
        let untouched = EditMembership {
            level: Sometimes::Missing,
            expires_at: Sometimes::Missing,
        };
        let changes = taylor
            .roles()
            .sync([
                (1, joined!(Membership { ..&untouched })),
                (2, joined!(Membership { ..&untouched })),
            ])
            .await?;
        assert!(
            changes.attached.is_empty() && changes.detached.is_empty() && changes.updated.is_empty(),
            "a sync whose values set no column changes no row"
        );
        let changes = taylor
            .roles()
            .attach_missing((2, joined!(Membership { ..&untouched })))
            .await?;
        assert_eq!(changes, SyncChanges::default());
        assert_eq!(row(2).await?.updated_at, at("2026-11-03T09:00:00Z"));

        let james = User::find_or_fail(3).await?;
        james.roles().attach((1, Membership::values().level("member"))).await?;
        let mut values = Membership::values().fill(input);
        values = values.expires_at(laravel::now());
        james.roles().update_join_row(1, values).await?;
        let admin = james.roles().joined().find_or_fail(1).await?.join;
        assert_eq!(
            (admin.level.as_str(), admin.expires_at),
            ("guest", Some(at("2026-11-03T10:00:00Z")))
        );

        Ok(())
    })
    .await
}

#[tokio::test]
async fn attach_fails_before_the_query_when_a_join_row_lacks_a_required_column() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            seed_roles().await?;
            let james = User::find_or_fail(3).await?;

            let error = james.roles().attach(1).await.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("without `level`; pass it with `joined!`, as in `attach((&role, joined!(Membership { level: .. })))`"),
                "{error}"
            );
            let error = james
                .roles()
                .attach([
                    (1, joined!(Membership { level: "member" })),
                    (2, joined!(Membership { expires_at: None })),
                ])
                .await
                .unwrap_err();
            assert!(error.to_string().contains("without `level`"), "{error}");
            assert_eq!(james.roles().count().await?, 0, "no row was inserted");

            Ok(())
        })
        .await
}

#[tokio::test]
async fn joined_queries_return_related_models_with_their_join_rows() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            seed_roles().await?;
            let taylor = User::find_or_fail(1).await?;
            let levels = |roles: &[Joined<Role, Membership>]| -> Vec<(String, String)> {
                roles
                    .iter()
                    .map(|role| (role.name.clone(), role.join.level.clone()))
                    .collect()
            };

            let roles = taylor
                .roles()
                .joined()
                .query(|roles| roles.order_by(Role::id).with(Role::users))
                .get()
                .await?;
            assert_eq!(
                levels(&roles),
                [("admin".into(), "owner".into()), ("editor".into(), "member".into())]
            );
            assert_eq!(roles[1].users.len(), 2);

            let first = taylor
                .roles()
                .joined()
                .query(|roles| roles.filter(!Membership::expires_at.is_null()))
                .first()
                .await?
                .unwrap();
            assert_eq!((first.name.as_str(), first.join.level.as_str()), ("editor", "member"));

            let page = taylor
                .roles()
                .joined()
                .query(|roles| roles.order_by(Role::id))
                .paginate(1)
                .await?;
            assert_eq!(page.last_page(), 2);
            assert_eq!(levels(page.items()), [("admin".into(), "owner".into())]);

            let editor = taylor.roles().joined().find(2).await?.unwrap();
            assert_eq!((editor.name.as_str(), editor.join.level.as_str()), ("editor", "member"));
            let abigail = User::find_or_fail(2).await?;
            assert!(
                abigail.roles().joined().find(1).await?.is_none(),
                "admin exists, but Abigail isn't linked to it"
            );
            let error = abigail.roles().joined().find_or_fail(1).await.unwrap_err();
            assert_eq!(error.status(), 404);

            let streamed: Vec<Joined<Role, Membership>> = taylor.roles().joined().cursor().try_collect().await?;
            assert_eq!(streamed.len(), 2);

            assert_eq!(
                taylor.roles().detach(&roles[0]).await?,
                1,
                "a joined model is a key to write"
            );
            assert_eq!(taylor.roles().count().await?, 1);

            Ok(())
        })
        .await
}

#[tokio::test]
async fn a_joined_model_serializes_its_join_row_under_join() -> laravel::Result<()> {
    app()
        .scope(async || {
            seed().await?;
            seed_roles().await?;
            let taylor = User::query()
                .with(User::roles.query(|roles| roles.filter(Role::id.eq(1))))
                .find_or_fail(1)
                .await?;

            let json = serde_json::to_value(&taylor)?;
            let role = &json["roles"][0];
            assert_eq!((&role["id"], &role["name"]), (&json!(1), &json!("admin")));
            assert_eq!(
                (&role["join"]["level"], &role["join"]["expires_at"]),
                (&json!("owner"), &json!(null))
            );
            assert!(role.get("users").is_none());

            let back: User = serde_json::from_value(json)?;
            assert_eq!(back.roles[0].join, taylor.roles[0].join);
            assert_eq!(back.roles[0].name, "admin");

            Ok(())
        })
        .await
}
