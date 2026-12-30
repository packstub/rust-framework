use crate::support::on_each_database;
use laravel::Application;
use laravel::config::database::ConnectionConfig;
use laravel::db::{self, col, values};
use laravel::numeric::Decimal;

fn app(connection: ConnectionConfig) -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(move |config, _| {
            config.database.default = "app".into();
            config.database.add_connection("app", connection);
        })
        .create()
}

async fn orders() -> laravel::Result<()> {
    db::default_connection()?
        .schema()
        .create("orders", |table| {
            table.id();
            table.string("status");
            table.integer("total");
        })
        .await?;
    db::table("orders")
        .insert([
            values! { status: "paid", total: 100 },
            values! { status: "paid", total: 250 },
            values! { status: "refunded", total: 40 },
            values! { status: "paid", total: 100 },
        ])
        .await?;

    Ok(())
}

async fn computed_amounts_compare_with_decimals_as_numbers(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        orders().await?;
        let minimum: Decimal = "100.00".parse()?;
        let totals = db::table("orders")
            .select(("status", col("total").sum().alias("revenue")))
            .group_by(["status"]);
        let paid = db::table(db::sub(totals, "totals"))
            .filter(col("revenue").gt(&minimum))
            .pluck::<String>("status")
            .await?;
        let deleted = db::table("orders")
            .filter(db::raw!("total * 2 < {minimum}"))
            .delete()
            .await?;

        assert_eq!((paid, deleted), (vec!["paid".to_owned()], 1));

        Ok(())
    })
    .await
}

async fn count_reads_the_rows_a_query_with_having_but_no_grouping_returns(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        orders().await?;
        let totals = db::table("orders")
            .select([col("total").sum().alias("revenue")])
            .having(col("total").sum().gt(400));

        assert_eq!(totals.pluck::<i64>("revenue").await?, [490]);
        assert_eq!(totals.count().await?, 1);
        let none = totals.clone().unordered().having(col("total").sum().gt(1000));
        assert_eq!(none.count().await?, 0);

        Ok(())
    })
    .await
}

async fn aggregates_of_derived_queries_read_qualified_columns_inside_expressions(
    app: Application,
) -> laravel::Result<()> {
    app.scope(async || {
        orders().await?;
        let distinct = db::table("orders").select(["orders.total"]).distinct();

        assert_eq!(distinct.sum::<i64>("orders.total").await?, Some(390));
        assert_eq!(distinct.sum::<i64>(col("orders.total") * 2).await?, Some(780));
        let first_two = db::table("orders").order_by("orders.id").limit(2);
        assert_eq!(
            first_two.max::<i64>(col("orders.total") - col("orders.id")).await?,
            Some(248)
        );

        Ok(())
    })
    .await
}

async fn aggregates_of_a_union_read_its_rows_when_its_first_query_is_grouped(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        orders().await?;
        let per_status = || {
            db::table("orders")
                .select(("status", col("total").sum().alias("revenue")))
                .group_by(["status"])
        };
        let union = db::union_all([
            per_status(),
            db::table("orders")
                .select(["status", "total"])
                .filter(col("total").lt(50)),
        ]);

        assert_eq!(union.count().await?, 3);
        assert_eq!(union.sum::<i64>("revenue").await?, Some(530));
        assert_eq!(union.max::<i64>("revenue").await?, Some(450));
        assert!(
            per_status().sum::<i64>("revenue").await.is_err(),
            "a grouped query still can't aggregate"
        );

        Ok(())
    })
    .await
}

async fn aggregates_of_a_union_read_columns_any_member_qualifies(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        orders().await?;
        let union = db::union_all([
            db::table("orders as paid")
                .select(["paid.total"])
                .filter(col("paid.status").eq("paid")),
            db::table("orders as refunded")
                .select(["refunded.total"])
                .filter(col("refunded.status").eq("refunded")),
        ]);

        assert_eq!(union.sum::<i64>("refunded.total").await?, Some(490));
        assert_eq!(union.max::<i64>(col("paid.total") * 2).await?, Some(500));
        let total = col("refunded.total");
        assert_eq!(union.max::<i64>(db::raw!("{total} * 2")).await?, Some(500));

        Ok(())
    })
    .await
}

async fn queries_order_by_a_subquerys_value(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        orders().await?;
        let peers = || {
            db::table("orders as peers")
                .select([col("*").count()])
                .filter(col("peers.status").eq(col("orders.status")))
        };

        let rarest_first = db::table("orders").order_by(peers().asc()).order_by(col("id").desc());
        assert_eq!(rarest_first.pluck::<i64>("id").await?, [3, 4, 2, 1]);
        let commonest_first = db::table("orders").order_by(peers().desc()).order_by("id");
        assert_eq!(commonest_first.pluck::<i64>("id").await?, [1, 2, 4, 3]);

        Ok(())
    })
    .await
}

fn pairs() -> db::Builder {
    db::table("orders").join("orders as peer", col("orders.id").lt(col("peer.id")))
}

async fn joined_aggregates_resolve_sources_and_aliases(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        orders().await?;
        let totals = pairs().select(["orders.total as first_total", "peer.total"]).distinct();
        assert_eq!(totals.sum::<i64>("orders.total").await?, Some(840));
        assert_eq!(totals.sum::<i64>("first_total").await?, Some(840));
        let limited = pairs()
            .select(["orders.id", "peer.id as later"])
            .order_by("later")
            .offset(1)
            .limit(2);
        assert_eq!(limited.max::<i64>("peer.id").await?, Some(3));
        let collapsed = pairs().select(["peer.total"]).distinct();
        assert_eq!(collapsed.count().await?, 3);
        assert_eq!(collapsed.sum::<i64>("peer.total").await?, Some(390));
        Ok(())
    })
    .await
}

async fn duplicate_column_names_do_not_change_aggregate_rows(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        orders().await?;
        let ids = pairs().select(["orders.id", "peer.id"]).distinct();
        assert_eq!(ids.max::<i64>("peer.id").await?, Some(4));
        assert_eq!(ids.count().await?, 6);
        assert_eq!(ids.paginate::<(i64, i64)>(2).page(1).await?.total(), 6);
        assert_eq!(pairs().limit(3).count().await?, 3);
        let wildcard = pairs().distinct();
        assert_eq!(wildcard.count().await?, 6);
        assert_eq!(wildcard.sum::<i64>("peer.total").await?, Some(630));
        let mixed = pairs().select(["orders.*", "peer.status"]).distinct();
        assert_eq!(mixed.count().await?, 5);
        let grouped = pairs().group_by([col("peer.total") + 1]);
        assert_eq!(grouped.count().await?, 3);
        Ok(())
    })
    .await
}

#[laravel::model::model]
pub struct Order {
    pub id: i64,
    pub status: String,
    pub total: i64,
}

async fn limited_joined_models_aggregate_their_own_columns(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        orders().await?;
        let pairs = Order::query().join("orders as peer", col("peer.id").gt(Order::id));
        let limited = pairs.clone().order_by(Order::id).limit(3);
        assert_eq!(limited.count().await?, 3);
        assert_eq!(limited.max::<i64>(Order::id).await?, Some(1));
        assert_eq!(limited.sum::<i64>(Order::total).await?, Some(300));
        assert_eq!(pairs.distinct().count().await?, 3);
        Ok(())
    })
    .await
}

async fn union_aggregates_read_joined_columns_by_position(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        orders().await?;
        let ids = || pairs().select(["orders.id", "peer.id"]);
        let union = db::union([ids(), ids()]);
        assert_eq!(union.count().await?, 6);
        assert_eq!(union.max::<i64>("peer.id").await?, Some(4));
        let limited = union.order_by("peer.id").limit(2);
        assert_eq!(limited.sum::<i64>("peer.id").await?, Some(5));
        let other = db::table("orders as later").select(["later.id", "later.total"]);
        let union = db::union_all([ids(), other]);
        assert_eq!(union.sum::<i64>("later.total").await?, Some(510));
        let stars = db::union([pairs(), pairs()]);
        assert_eq!(stars.sum::<i64>("peer.total").await?, Some(630));
        Ok(())
    })
    .await
}

on_each_database! {
    computed_amounts_compare_with_decimals_as_numbers => "laravel_agg_decimal",
    joined_aggregates_resolve_sources_and_aliases => "laravel_agg_join_alias",
    duplicate_column_names_do_not_change_aggregate_rows => "laravel_agg_duplicate",
    limited_joined_models_aggregate_their_own_columns => "laravel_agg_join_model",
    union_aggregates_read_joined_columns_by_position => "laravel_agg_union_position",
    count_reads_the_rows_a_query_with_having_but_no_grouping_returns => "laravel_aggregates_having",
    aggregates_of_derived_queries_read_qualified_columns_inside_expressions => "laravel_aggregates_derived",
    aggregates_of_a_union_read_its_rows_when_its_first_query_is_grouped => "laravel_aggregates_union",
    aggregates_of_a_union_read_columns_any_member_qualifies => "laravel_aggregates_union_qualified",
    queries_order_by_a_subquerys_value => "laravel_aggregates_subquery_order",
}
