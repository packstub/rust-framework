use crate::support::{on_each_database, statements};
use laravel::config::database::ConnectionConfig;
use laravel::db;
use laravel::model::{
    HasMany, HasManyThrough, HasOne, HasOneThrough, ModelList, MorphMany, MorphOne, MorphTo, MorphType, Relation,
    create, model, morph, update,
};
use laravel::str::Uuid;
use laravel::testing::prelude::*;

#[model]
pub struct Project {
    pub id: i64,
    pub name: String,
    #[has_many]
    pub environments: HasMany<Environment>,
    #[has_many_through(Project::environments, Environment::deployments)]
    pub deployments: HasManyThrough<Deployment>,
    #[has_one_through(Project::environments, Environment::deployments, latest_of_many)]
    pub latest_deployment: HasOneThrough<Option<Deployment>>,
    #[morph_many(Note::notable)]
    pub notes: MorphMany<Note>,
    #[morph_one(Note::notable, latest_of_many)]
    pub latest_note: MorphOne<Option<Note>>,
    #[has_many_through(Project::notes, Note::replies)]
    pub replies: HasManyThrough<Reply>,
}

#[model]
pub struct Environment {
    pub id: i64,
    pub project_id: i64,
    pub name: String,
    #[has_many]
    pub deployments: HasMany<Deployment>,
    #[has_one(latest_of_many)]
    pub latest_deployment: HasOne<Option<Deployment>>,
    #[has_one(oldest_of_many)]
    pub first_deployment: HasOne<Option<Deployment>>,
    #[has_one(of_many(Deployment::size, max))]
    pub largest_deployment: HasOne<Option<Deployment>>,
    #[morph_many(Note::notable)]
    pub notes: MorphMany<Note>,
    #[has_one(latest_of_many)]
    pub latest_release: HasOne<Option<Release>>,
    #[has_one(of_many(Release::size, max))]
    pub largest_release: HasOne<Option<Release>>,
}

/// A row with a `Uuid` key, which PostgreSQL's `max` and `min` don't accept.
#[model]
pub struct Release {
    pub id: Uuid,
    pub environment_id: i64,
    pub size: i64,
}

#[model]
pub struct Deployment {
    pub id: i64,
    pub environment_id: i64,
    pub commit: String,
    pub size: Option<i64>,
}

#[morph]
pub enum Notable {
    Project(Project),
    Environment(Environment),
}

#[model]
pub struct Note {
    pub id: i64,
    pub body: String,
    pub notable_type: MorphType<Notable>,
    pub notable_id: i64,
    #[morph_to]
    pub notable: MorphTo<Notable>,
    #[has_many]
    pub replies: HasMany<Reply>,
}

#[model]
pub struct Reply {
    pub id: i64,
    pub note_id: i64,
    pub body: String,
}

#[model]
pub struct Mechanic {
    pub id: i64,
    pub name: String,
    #[has_one]
    pub car: HasOne<Option<Car>>,
    #[has_one_through(Mechanic::car, Car::owner)]
    pub car_owner: HasOneThrough<Option<Owner>>,
}

#[model]
pub struct Car {
    pub id: i64,
    pub mechanic_id: i64,
    #[has_one]
    pub owner: HasOne<Option<Owner>>,
}

#[model]
pub struct Owner {
    pub id: i64,
    pub car_id: i64,
    pub name: String,
}

#[model]
pub struct Category {
    pub id: i64,
    pub parent_id: Option<i64>,
    pub name: String,
    #[has_many(foreign_key = "parent_id")]
    pub children: HasMany<Category>,
    #[has_many_through(Category::children, Category::children)]
    pub grandchildren: HasManyThrough<Category>,
    #[has_one(foreign_key = "parent_id", latest_of_many)]
    pub latest_child: HasOne<Option<Category>>,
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
                    route.get(
                        "/projects/{project}/deployments/{deployment}",
                        |project: Project, deployment: Deployment| async move {
                            format!("{}: {}", project.name, deployment.commit)
                        },
                    );
                    route.get(
                        "/environments/{environment}/deployments/{deployment}",
                        |environment: Environment, deployment: Deployment| async move {
                            format!("{}: {}", environment.name, deployment.commit)
                        },
                    );
                });
            });
        })
        .create()
}

/// Project 1 has the environments `production` (1) and `staging` (2), project 2 has
/// `production` (3) and `preview` (4), and project 3 has none.
///
/// | Deployment | Environment | Size |
/// | --- | --- | --- |
/// | 1 `a` | 1 | 10 |
/// | 2 `b` | 2 | `NULL` |
/// | 3 `c` | 1 | 30 |
/// | 4 `d` | 3 | 30 |
/// | 5 `e` | 3 | 30 |
/// | 6 `f` | 2 | 5 |
///
/// Notes 1 and 3 are on project 1, and notes 2 and 4 on environment 1, which shares its key. Each
/// of notes 1, 2, and 3 has one reply. Mechanic Ann's car has an owner, and Bob's has none. The
/// category `root` has the children `a` and `b`, which have the children `x` and `y`.
async fn seed() -> laravel::Result<()> {
    let connection = db::default_connection()?;
    connection
        .schema()
        .create("projects", |table| {
            table.id();
            table.string("name");
        })
        .await?;
    connection
        .schema()
        .create("environments", |table| {
            table.id();
            table.big_integer("project_id");
            table.string("name");
        })
        .await?;
    connection
        .schema()
        .create("deployments", |table| {
            table.id();
            table.big_integer("environment_id");
            table.string("commit");
            table.big_integer("size").nullable();
        })
        .await?;
    connection
        .schema()
        .create("notes", |table| {
            table.id();
            table.string("body");
            table.morphs("notable");
        })
        .await?;
    connection
        .schema()
        .create("replies", |table| {
            table.id();
            table.big_integer("note_id");
            table.string("body");
        })
        .await?;
    connection
        .schema()
        .create("mechanics", |table| {
            table.id();
            table.string("name");
        })
        .await?;
    connection
        .schema()
        .create("cars", |table| {
            table.id();
            table.big_integer("mechanic_id");
        })
        .await?;
    connection
        .schema()
        .create("owners", |table| {
            table.id();
            table.big_integer("car_id");
            table.string("name");
        })
        .await?;
    connection
        .schema()
        .create("releases", |table| {
            table.uuid("id").primary();
            table.big_integer("environment_id");
            table.big_integer("size");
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

    db::table("projects")
        .insert([
            db::values! { name: "Cloud" },
            db::values! { name: "Forge" },
            db::values! { name: "Vapor" },
        ])
        .await?;
    db::table("environments")
        .insert([
            db::values! { project_id: 1, name: "production" },
            db::values! { project_id: 1, name: "staging" },
            db::values! { project_id: 2, name: "production" },
            db::values! { project_id: 2, name: "preview" },
        ])
        .await?;
    db::table("deployments")
        .insert([
            db::values! { environment_id: 1, commit: "a", size: 10 },
            db::values! { environment_id: 2, commit: "b", size: None::<i64> },
            db::values! { environment_id: 1, commit: "c", size: 30 },
            db::values! { environment_id: 3, commit: "d", size: 30 },
            db::values! { environment_id: 3, commit: "e", size: 30 },
            db::values! { environment_id: 2, commit: "f", size: 5 },
        ])
        .await?;
    db::table("notes")
        .insert([
            db::values! { body: "n1", notable_type: "project", notable_id: 1 },
            db::values! { body: "n2", notable_type: "environment", notable_id: 1 },
            db::values! { body: "n3", notable_type: "project", notable_id: 1 },
            db::values! { body: "n4", notable_type: "environment", notable_id: 1 },
        ])
        .await?;
    db::table("replies")
        .insert([
            db::values! { note_id: 1, body: "r1" },
            db::values! { note_id: 2, body: "r2" },
            db::values! { note_id: 3, body: "r3" },
        ])
        .await?;
    db::table("mechanics")
        .insert([db::values! { name: "Ann" }, db::values! { name: "Bob" }])
        .await?;
    db::table("cars")
        .insert([db::values! { mechanic_id: 1 }, db::values! { mechanic_id: 2 }])
        .await?;
    db::table("owners")
        .insert(db::values! { car_id: 1, name: "Cleo" })
        .await?;
    db::table("categories")
        .insert([
            db::values! { parent_id: None::<i64>, name: "root" },
            db::values! { parent_id: 1, name: "a" },
            db::values! { parent_id: 1, name: "b" },
            db::values! { parent_id: 2, name: "x" },
            db::values! { parent_id: 3, name: "y" },
            db::values! { parent_id: None::<i64>, name: "lone" },
        ])
        .await?;

    Ok(())
}

/// The commits of `deployments`, sorted.
fn commits(deployments: &[Deployment]) -> Vec<&str> {
    let mut commits: Vec<&str> = deployments
        .iter()
        .map(|deployment| deployment.commit.as_str())
        .collect();
    commits.sort_unstable();
    commits
}

fn commit(deployment: &Option<Deployment>) -> Option<&str> {
    deployment.as_ref().map(|deployment| deployment.commit.as_str())
}

fn names(projects: &[Project]) -> Vec<&str> {
    projects.iter().map(|project| project.name.as_str()).collect()
}

async fn has_many_through_loads_each_parents_rows_with_one_query(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        seed().await?;

        let (projects, queries) = statements(async || {
            Project::query()
                .with(Project::deployments)
                .order_by(Project::id)
                .get()
                .await
        })
        .await?;
        assert_eq!(queries.len(), 2, "{queries:#?}");
        assert_eq!(commits(&projects[0].deployments), ["a", "b", "c", "f"]);
        assert_eq!(commits(&projects[1].deployments), ["d", "e"]);
        assert_eq!(commits(&projects[2].deployments), Vec::<&str>::new());

        let cloud = Project::find_or_fail(1).await?;
        assert_eq!(commits(&cloud.deployments().get().await?), ["a", "b", "c", "f"]);
        assert_eq!(cloud.deployments().count().await?, 4);
        let production = cloud
            .deployments()
            .filter(Environment::name.eq("production"))
            .get()
            .await?;
        assert_eq!(commits(&production), ["a", "c"]);
        assert_eq!(
            cloud.deployments().find(4).await?.map(|deployment| deployment.commit),
            None,
            "deployment 4 is another project's"
        );

        let newest = Project::query()
            .with(Project::deployments.query(|deployments| deployments.order_by(Deployment::id.desc()).limit(1)))
            .order_by(Project::id)
            .get()
            .await?;
        assert_eq!(commits(&newest[0].deployments), ["f"]);
        assert_eq!(commits(&newest[1].deployments), ["e"]);

        let mut projects = Project::query().order_by(Project::id).get().await?;
        projects[0].load(Project::deployments).await?;
        let ((), queries) = statements(async || projects.load_missing(Project::deployments).await).await?;
        assert_eq!(queries.len(), 1, "{queries:#?}");
        assert_eq!(commits(&projects[1].deployments), ["d", "e"]);

        Ok(())
    })
    .await
}

async fn has_many_through_counts_and_filters_through_the_intermediate_rows(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        seed().await?;

        let projects = Project::query()
            .with_count(Project::deployments)
            .order_by(Project::id)
            .get()
            .await?;
        let counts: Vec<u64> = projects.iter().map(|project| project.deployments.count()).collect();
        assert_eq!(counts, [4, 2, 0]);

        let deployed = Project::query()
            .has(Project::deployments)
            .order_by(Project::id)
            .get()
            .await?;
        assert_eq!(names(&deployed), ["Cloud", "Forge"]);
        let undeployed = Project::query().doesnt_have(Project::deployments).get().await?;
        assert_eq!(names(&undeployed), ["Vapor"]);
        let large = Project::query()
            .has_where(Project::deployments, Deployment::size.gt(20))
            .order_by(Project::id)
            .get()
            .await?;
        assert_eq!(names(&large), ["Cloud", "Forge"]);
        let staged = Project::query()
            .has_where(Project::deployments, Environment::name.eq("staging"))
            .get()
            .await?;
        assert_eq!(names(&staged), ["Cloud"]);
        let either = Project::query()
            .filter(Project::deployments.exists() | Project::name.eq("Vapor"))
            .order_by(Project::id)
            .get()
            .await?;
        assert_eq!(names(&either), ["Cloud", "Forge", "Vapor"]);
        let unstaged = Project::query()
            .doesnt_have_where(Project::deployments, Environment::name.eq("staging"))
            .order_by(Project::id)
            .get()
            .await?;
        assert_eq!(names(&unstaged), ["Forge", "Vapor"]);

        let forge = Project::first_where(Project::name.eq("Forge")).await?.unwrap();
        let rolled_back = update!(forge.deployments() { commit: "rolled-back" }).await?;
        assert_eq!(
            rolled_back, 2,
            "the join to the intermediate table moves into a subquery of keys"
        );
        let rolled_back = Deployment::query()
            .filter(Deployment::commit.eq("rolled-back"))
            .count()
            .await?;
        assert_eq!(rolled_back, 2, "only Forge's deployments change");

        let message =
            "`Project::deployments` only reads, so it can't create; create through `Environment::deployments`";
        let error = forge.deployments().create().commit("z").await.unwrap_err();
        assert_eq!(error.to_string(), message);
        let error = create!(forge.deployments() { commit: "z" }).await.unwrap_err();
        assert_eq!(error.to_string(), message);
        let error = forge
            .deployments()
            .filter(Deployment::size.gt(0))
            .create_many([create!(Deployment { commit: "z", .. })])
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), message);
        assert_eq!(Deployment::query().count().await?, 6, "no row is inserted");

        Ok(())
    })
    .await
}

async fn has_one_through_holds_the_related_row_or_none(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        seed().await?;

        let mechanics = Mechanic::query()
            .with(Mechanic::car_owner)
            .with_count(Mechanic::car_owner)
            .order_by(Mechanic::id)
            .get()
            .await?;
        let owners: Vec<Option<&str>> = mechanics
            .iter()
            .map(|mechanic| mechanic.car_owner.as_ref().map(|owner| owner.name.as_str()))
            .collect();
        assert_eq!(owners, [Some("Cleo"), None]);
        let counts: Vec<u64> = mechanics.iter().map(|mechanic| mechanic.car_owner.count()).collect();
        assert_eq!(counts, [1, 0]);
        let ann = Mechanic::find_or_fail(1).await?;
        assert_eq!(
            ann.car_owner().first().await?.map(|owner| owner.name),
            Some("Cleo".to_owned())
        );

        Ok(())
    })
    .await
}

async fn a_through_relation_from_morph_many_reads_only_the_parents_type(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        seed().await?;

        let projects = Project::query()
            .with((Project::replies, Project::latest_note))
            .with_count(Project::replies)
            .order_by(Project::id)
            .get()
            .await?;
        let mut replies: Vec<&str> = projects[0].replies.iter().map(|reply| reply.body.as_str()).collect();
        replies.sort_unstable();
        assert_eq!(replies, ["r1", "r3"], "reply r2 is on environment 1's note");
        assert_eq!(projects[0].replies.count(), 2);
        assert_eq!(
            projects[0].latest_note.as_ref().map(|note| note.body.as_str()),
            Some("n3")
        );
        assert!(projects[1].replies.is_empty());
        assert!(projects[1].latest_note.is_none());

        Ok(())
    })
    .await
}

async fn a_through_relation_of_one_table_aliases_the_intermediate_rows(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        seed().await?;

        let categories = Category::query()
            .with(Category::grandchildren)
            .with_count(Category::grandchildren)
            .order_by(Category::id)
            .get()
            .await?;
        let mut grandchildren: Vec<&str> = categories[0]
            .grandchildren
            .iter()
            .map(|category| category.name.as_str())
            .collect();
        grandchildren.sort_unstable();
        assert_eq!(grandchildren, ["x", "y"]);
        let counts: Vec<u64> = categories
            .iter()
            .map(|category| category.grandchildren.count())
            .collect();
        assert_eq!(counts, [2, 0, 0, 0, 0, 0]);

        let grandparents = Category::query().has(Category::grandchildren).get().await?;
        let grandparents: Vec<&str> = grandparents.iter().map(|category| category.name.as_str()).collect();
        assert_eq!(grandparents, ["root"]);

        Ok(())
    })
    .await
}

async fn aggregates_and_count_filters_reach_rows_through_the_intermediate_table(
    app: Application,
) -> laravel::Result<()> {
    app.scope(async || {
        seed().await?;

        let projects = Project::query()
            .with_sum(Project::deployments, Deployment::size)
            .with_max(Project::deployments, Deployment::size)
            .with_min(Project::deployments, Deployment::commit)
            .with_avg(Project::deployments, Deployment::size)
            .with_exists(Project::deployments)
            .order_by(Project::id)
            .get()
            .await?;
        let values: Vec<_> = projects
            .iter()
            .map(|project| {
                (
                    project.deployments.sum(Deployment::size),
                    project.deployments.max(Deployment::size),
                    project.deployments.min(Deployment::commit),
                    project.deployments.avg(Deployment::size),
                    project.deployments.exists(),
                )
            })
            .collect();
        assert_eq!(
            values,
            [
                (45, Some(30), Some("a".to_owned()), Some(15.0), true),
                (60, Some(30), Some("d".to_owned()), Some(30.0), true),
                (0, None, None, None, false),
            ],
            "a NULL size counts in no sum or average"
        );

        let busy = Project::query()
            .filter(Project::deployments.count().ge(3))
            .pluck(Project::name)
            .await?;
        assert_eq!(busy, ["Cloud"]);
        let produced = Project::query()
            .filter(
                Project::deployments
                    .count_where(Environment::name.eq("production"))
                    .eq(2),
            )
            .order_by(Project::id)
            .pluck(Project::name)
            .await?;
        assert_eq!(
            produced,
            ["Cloud", "Forge"],
            "the condition reads the intermediate table"
        );
        let grandparents = Category::query()
            .filter(Category::grandchildren.count().eq(2))
            .pluck(Category::name)
            .await?;
        assert_eq!(grandparents, ["root"]);

        let (environments, queries) = statements(async || {
            Environment::query()
                .with_exists(Environment::latest_deployment)
                .with_max(Environment::latest_deployment, Deployment::size)
                .with_count(Environment::deployments)
                .order_by(Environment::id)
                .get()
                .await
        })
        .await?;
        let latest: Vec<(bool, Option<i64>, u64)> = environments
            .iter()
            .map(|environment| {
                (
                    environment.latest_deployment.exists(),
                    environment.latest_deployment.max(Deployment::size),
                    environment.deployments.count(),
                )
            })
            .collect();
        assert_eq!(
            latest,
            [
                (true, Some(30), 2),
                (true, Some(5), 2),
                (true, Some(30), 2),
                (false, None, 0),
            ],
            "an aggregate of one of many reads only the picked row"
        );
        assert!(
            queries[1].contains("group by ") && queries[2].contains("group by "),
            "of_many aggregates stay grouped so the picked set runs once: {queries:#?}"
        );

        let (projects, queries) = statements(async || {
            Project::query()
                .with_exists(Project::deployments)
                .with_max(Project::deployments, Deployment::size)
                .order_by(Project::id)
                .get()
                .await
        })
        .await?;
        let through: Vec<(bool, Option<i64>)> = projects
            .iter()
            .map(|project| (project.deployments.exists(), project.deployments.max(Deployment::size)))
            .collect();
        assert_eq!(through, [(true, Some(30)), (true, Some(30)), (false, None)]);
        assert_eq!(
            queries.len(),
            2,
            "through exists inlines into the main select while max stays grouped: {queries:#?}"
        );
        assert!(
            queries[0].contains("exists (") && !queries[0].contains("group by"),
            "through exists correlates in the main select so it stops at the first match: {queries:#?}"
        );
        assert!(
            queries[1].contains("group by "),
            "through max stays grouped instead of repeating the join per parent: {queries:#?}"
        );

        let mut projects = Project::query().order_by(Project::id).get().await?;
        projects
            .load_sum(
                Project::replies.query(|replies| replies.filter(Reply::body.ne("r3"))),
                Reply::id,
            )
            .await?;
        let sums: Vec<i64> = projects.iter().map(|project| project.replies.sum(Reply::id)).collect();
        assert_eq!(
            sums,
            [1, 0, 0],
            "a through relation from `#[morph_many]` reads only the project's notes"
        );

        Ok(())
    })
    .await
}

async fn of_many_picks_one_row_per_parent(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        seed().await?;

        let environments = Environment::query()
            .with((
                Environment::latest_deployment,
                Environment::first_deployment,
                Environment::largest_deployment,
            ))
            .order_by(Environment::id)
            .get()
            .await?;
        let latest: Vec<Option<&str>> = environments.iter().map(|it| commit(&it.latest_deployment)).collect();
        assert_eq!(latest, [Some("c"), Some("f"), Some("e"), None]);
        let first: Vec<Option<&str>> = environments.iter().map(|it| commit(&it.first_deployment)).collect();
        assert_eq!(first, [Some("a"), Some("b"), Some("d"), None]);
        // Deployment `b` has no size, and `d` and `e` tie, so the larger key wins...
        let largest: Vec<Option<&str>> = environments.iter().map(|it| commit(&it.largest_deployment)).collect();
        assert_eq!(largest, [Some("c"), Some("f"), Some("e"), None]);

        let projects = Project::query()
            .with(Project::latest_deployment)
            .order_by(Project::id)
            .get()
            .await?;
        let latest: Vec<Option<&str>> = projects.iter().map(|it| commit(&it.latest_deployment)).collect();
        assert_eq!(latest, [Some("f"), Some("e"), None]);

        let production = Environment::find_or_fail(1).await?;
        assert_eq!(
            production.latest_deployment().first().await?.map(|it| it.commit),
            Some("c".to_owned())
        );
        let cloud = Project::find_or_fail(1).await?;
        assert_eq!(cloud.latest_deployment().get().await?.len(), 1);

        Ok(())
    })
    .await
}

/// A subquery correlated with each related row runs once per row, which MySQL makes quadratic in a
/// parent's related rows, so `of_many` joins a grouped `max`/`min` subquery without `row_number()`.
async fn of_many_picks_among_the_parents_rows_at_once(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        seed().await?;
        let grouped = |sql: &String| sql.contains("group by") && !sql.contains("row_number()");

        let (environments, queries) = statements(async || {
            Environment::query()
                .with(Environment::largest_deployment)
                .with_count(Environment::latest_deployment)
                .order_by(Environment::id)
                .get()
                .await
        })
        .await?;
        assert_eq!(queries.len(), 3, "{queries:#?}");
        assert!(queries[1..].iter().all(grouped), "{queries:#?}");
        let largest: Vec<Option<&str>> = environments.iter().map(|it| commit(&it.largest_deployment)).collect();
        assert_eq!(largest, [Some("c"), Some("f"), Some("e"), None]);
        let counts: Vec<u64> = environments.iter().map(|it| it.latest_deployment.count()).collect();
        assert_eq!(counts, [1, 1, 1, 0]);

        let production = Environment::find_or_fail(1).await?;
        let (latest, queries) = statements(async || production.latest_deployment().first().await).await?;
        assert!(queries.iter().all(grouped), "{queries:#?}");
        assert_eq!(latest.map(|it| it.commit), Some("c".to_owned()));

        let (matched, queries) = statements(async || {
            Environment::query()
                .has_where(Environment::latest_deployment, Deployment::commit.eq("c"))
                .get()
                .await
        })
        .await?;
        assert!(queries.iter().all(grouped), "{queries:#?}");
        assert_eq!(matched.into_iter().map(|it| it.id).collect::<Vec<_>>(), [1]);

        Ok(())
    })
    .await
}

/// `has`, `count`, and eager loading pick by a `Uuid` key, which PostgreSQL can't `max`, and
/// through a self-relation, whose pick must compare each child with its own parent.
async fn of_many_picks_by_uuid_keys_and_in_self_relations(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        seed().await?;
        db::table("releases")
            .insert([
                db::values! { id: Uuid::from_u128(1), environment_id: 1, size: 20 },
                db::values! { id: Uuid::from_u128(2), environment_id: 1, size: 10 },
                db::values! { id: Uuid::from_u128(3), environment_id: 1, size: 20 },
                db::values! { id: Uuid::from_u128(4), environment_id: 2, size: 5 },
            ])
            .await?;
        let ids = |environments: Vec<Environment>| environments.into_iter().map(|it| it.id).collect::<Vec<_>>();

        let environments = Environment::query()
            .with((Environment::latest_release, Environment::largest_release))
            .order_by(Environment::id)
            .get()
            .await?;
        let latest: Vec<Option<Uuid>> = environments
            .iter()
            .map(|it| it.latest_release.as_ref().map(|it| it.id))
            .collect();
        assert_eq!(latest, [Some(Uuid::from_u128(3)), Some(Uuid::from_u128(4)), None, None]);
        // Releases 1 and 3 tie on size, so the larger key wins...
        let largest: Vec<Option<Uuid>> = environments
            .iter()
            .map(|it| it.largest_release.as_ref().map(|it| it.id))
            .collect();
        assert_eq!(
            largest,
            [Some(Uuid::from_u128(3)), Some(Uuid::from_u128(4)), None, None]
        );

        let small = Environment::query()
            .has_where(Environment::latest_release, Release::size.lt(10))
            .get()
            .await?;
        assert_eq!(ids(small), [2]);
        let counted = Environment::query()
            .filter(Environment::largest_release.count().ge(1))
            .order_by(Environment::id)
            .get()
            .await?;
        assert_eq!(ids(counted), [1, 2]);

        let names = |categories: Vec<Category>| categories.into_iter().map(|it| it.name).collect::<Vec<_>>();
        let parents = Category::query()
            .has(Category::latest_child)
            .order_by(Category::id)
            .get()
            .await?;
        assert_eq!(names(parents), ["root", "a", "b"]);
        let on_a = Category::query()
            .has_where(Category::latest_child, Category::name.eq("a"))
            .get()
            .await?;
        assert_eq!(names(on_a), Vec::<String>::new(), "`a` isn't root's latest child");
        let on_b = Category::query()
            .has_where(Category::latest_child, Category::name.eq("b"))
            .get()
            .await?;
        assert_eq!(names(on_b), ["root"]);

        Ok(())
    })
    .await
}

async fn conditions_on_of_many_apply_after_the_pick(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        seed().await?;

        let ids = |environments: Vec<Environment>| environments.into_iter().map(|it| it.id).collect::<Vec<_>>();
        let on_a = Environment::query()
            .has_where(Environment::latest_deployment, Deployment::commit.eq("a"))
            .get()
            .await?;
        assert_eq!(
            ids(on_a),
            Vec::<i64>::new(),
            "`a` isn't environment 1's latest deployment"
        );
        let on_c = Environment::query()
            .has_where(Environment::latest_deployment, Deployment::commit.eq("c"))
            .get()
            .await?;
        assert_eq!(ids(on_c), [1]);
        let deployed = Environment::query()
            .has(Environment::latest_deployment)
            .order_by(Environment::id)
            .get()
            .await?;
        assert_eq!(ids(deployed), [1, 2, 3]);

        let environments = Environment::query()
            .with(Environment::latest_deployment.query(|deployments| deployments.filter(Deployment::commit.ne("c"))))
            .with_count(Environment::latest_deployment)
            .order_by(Environment::id)
            .get()
            .await?;
        let latest: Vec<Option<&str>> = environments.iter().map(|it| commit(&it.latest_deployment)).collect();
        assert_eq!(latest, [None, Some("f"), Some("e"), None]);
        let counts: Vec<u64> = environments.iter().map(|it| it.latest_deployment.count()).collect();
        assert_eq!(counts, [1, 1, 1, 0]);

        let projects = Project::query()
            .has_where(Project::latest_deployment, Deployment::size.is_null())
            .get()
            .await?;
        assert_eq!(names(&projects), Vec::<&str>::new());

        Ok(())
    })
    .await
}

async fn a_nested_binding_scopes_through_has_many_through(app: Application) -> laravel::Result<()> {
    app.scope(async || seed().await).await?;

    app.get("/projects/1/deployments/6")
        .await
        .assert_ok()
        .assert_see("Cloud: f");
    app.get("/projects/2/deployments/4")
        .await
        .assert_ok()
        .assert_see("Forge: d");
    app.get("/projects/1/deployments/4").await.assert_not_found();
    app.get("/projects/3/deployments/1").await.assert_not_found();
    app.get("/environments/1/deployments/1")
        .await
        .assert_ok()
        .assert_see("production: a");

    Ok(())
}

on_each_database! {
    has_many_through_loads_each_parents_rows_with_one_query => "laravel_through_load",
    has_many_through_counts_and_filters_through_the_intermediate_rows => "laravel_through_has",
    has_one_through_holds_the_related_row_or_none => "laravel_through_one",
    a_through_relation_from_morph_many_reads_only_the_parents_type => "laravel_through_morph",
    a_through_relation_of_one_table_aliases_the_intermediate_rows => "laravel_through_self",
    of_many_picks_one_row_per_parent => "laravel_of_many_pick",
    of_many_picks_among_the_parents_rows_at_once => "laravel_of_many_ranked",
    of_many_picks_by_uuid_keys_and_in_self_relations => "laravel_of_many_uuid",
    conditions_on_of_many_apply_after_the_pick => "laravel_of_many_conditions",
    a_nested_binding_scopes_through_has_many_through => "laravel_through_bindings",
    aggregates_and_count_filters_reach_rows_through_the_intermediate_table => "laravel_through_aggregates",
}
