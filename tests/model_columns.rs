//! Model columns of application types: `laravel::Newtype` structs, `laravel::Enum` enums, `db::Json`
//! structs, and `db::Embed` structs over several columns, through creates, factories, filters,
//! updates, validation, and serialization.

use std::fmt;
use std::ops::{Add, Sub};

use crate::support::on_each_database;
use laravel::config::database::ConnectionConfig;
use laravel::db::{self, col, values};
use laravel::model::{BelongsTo, Faker, Fill, HasMany, IntoCreate, create, factory, model, update};
use laravel::testing::prelude::*;
use laravel::validation::Valid;
use serde::{Deserialize, Serialize};
use serde_json::json;

/// A newtype whose constructor checks its value, which request decoding runs through `try_from`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, laravel::Newtype)]
#[serde(try_from = "String")]
pub struct Email(String);

impl TryFrom<String> for Email {
    type Error = &'static str;

    fn try_from(address: String) -> Result<Self, Self::Error> {
        if address.contains('@') {
            Ok(Self(address))
        } else {
            Err("must be an email address")
        }
    }
}

fn email(address: &str) -> Email {
    Email(address.to_owned())
}

/// A newtype key, which the database assigns as it does an `i64`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, laravel::Newtype)]
pub struct CustomerId(i64);

impl fmt::Display for CustomerId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// A newtype with `Add` and `Sub`, so `update!` takes `+=` and `-=` on its columns.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, laravel::Newtype)]
pub struct Cents(i64);

impl Add for Cents {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self(self.0 + other.0)
    }
}

impl Sub for Cents {
    type Output = Self;

    fn sub(self, other: Self) -> Self {
        Self(self.0 - other.0)
    }
}

/// A newtype with a named field.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, laravel::Newtype)]
pub struct Locale {
    tag: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, laravel::Enum)]
#[serde(rename_all = "snake_case")]
pub enum Plan {
    Free,
    Pro,
}

/// A JSON column that requests also fill and validate field by field.
#[laravel::input]
#[derive(Clone, Debug, PartialEq, Serialize, db::Json)]
pub struct Address {
    city: String,
    #[validate(min_length(2), max_length(2))]
    country: String,
}

fn address(city: &str) -> Address {
    Address {
        city: city.to_owned(),
        country: "US".to_owned(),
    }
}

#[model]
pub struct Customer {
    pub id: CustomerId,
    pub email: Email,
    pub backup_email: Option<Email>,
    pub balance: Cents,
    pub credit: Option<Cents>,
    pub locale: Locale,
    pub plan: Plan,
    pub address: Address,
    pub billing_address: Option<Address>,
    #[has_many]
    pub orders: HasMany<Order>,
}

#[model]
pub struct Order {
    pub id: i64,
    pub customer_id: CustomerId,
    pub total: Cents,
    #[belongs_to]
    pub customer: BelongsTo<Customer>,
}

/// A value object over two columns, such as `total_amount` and `total_currency`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, db::Embed)]
pub struct Money {
    pub amount: i64,
    pub currency: String,
}

fn usd(amount: i64) -> Money {
    Money {
        amount,
        currency: "USD".to_owned(),
    }
}

#[model]
#[derive(PartialEq)]
pub struct Invoice {
    pub id: i64,
    pub number: String,
    #[embed]
    pub total: Money,
    #[embed(prefix = "paid")]
    pub paid: Money,
}

#[derive(Fill)]
#[fills(Invoice)]
pub struct Payment {
    pub paid: Money,
}

#[factory(Customer)]
pub struct CustomerFactory;

impl CustomerFactory {
    fn definition(fake: &mut Faker) -> impl IntoCreate<Customer> {
        create!(Customer {
            email: Email(fake.unique().email()),
            balance: Cents(0),
            locale: (Locale { tag: "en_US".into() }),
            plan: Plan::Free,
            address: (Address {
                city: fake.city(),
                country: "US".into(),
            }),
        })
    }
}

#[laravel::input(fills = Customer)]
#[validate(anyone)]
pub struct NewCustomer {
    #[validate(unique(Customer::email))]
    pub email: Email,
    pub balance: Cents,
    pub locale: Locale,
    pub plan: Plan,
    pub address: Address,
}

async fn store_customer(Valid(input): Valid<NewCustomer>) -> laravel::Result<laravel::http::Json<Customer>> {
    Ok(laravel::http::Json(Customer::create().fill(input).await?))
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
                route.post("/customers", store_customer);
                route.get(
                    "/customers/{customer}",
                    |customer: Customer| async move { customer.email.0 },
                );
            });
        })
        .create()
}

async fn create_table() -> laravel::Result<()> {
    db::default_connection()?
        .schema()
        .create("customers", |table| {
            table.id();
            table.string("email").unique();
            table.string("backup_email").nullable();
            table.big_integer("balance");
            table.big_integer("credit").nullable();
            table.string("locale");
            table.string("plan");
            table.json("address");
            table.json("billing_address").nullable();
        })
        .await?;
    db::default_connection()?
        .schema()
        .create("orders", |table| {
            table.id();
            table.big_integer("customer_id");
            table.big_integer("total");
        })
        .await?;
    db::default_connection()?
        .schema()
        .create("invoices", |table| {
            table.id();
            table.string("number").unique();
            table.big_integer("total_amount");
            table.string("total_currency");
            table.big_integer("paid_amount");
            table.string("paid_currency");
        })
        .await?;

    Ok(())
}

#[tokio::test]
async fn instance_update_applies_arithmetic_to_assigned_embedded_columns() -> laravel::Result<()> {
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize, db::Embed)]
    pub struct Dimensions {
        pub width: i64,
        pub height: i64,
    }

    #[model(table = "parcels")]
    pub struct Parcel {
        pub id: i64,
        #[embed]
        pub size: Dimensions,
    }

    #[derive(Fill)]
    #[fills(Parcel)]
    struct OptionalParcel {
        size: laravel::validation::Sometimes<Dimensions>,
    }

    let app = Application::configure()
        .replace_env(laravel::config::Env::from_iter([("DATABASE_URL", "sqlite::memory:")]))
        .create();

    app.scope(async || {
        db::default_connection()?
            .schema()
            .create("parcels", |table| {
                table.id();
                table.big_integer("size_width");
                table.big_integer("size_height");
            })
            .await?;

        let mut parcel = create!(Parcel {
            size: (Dimensions { width: 10, height: 11 })
        })
        .await?;
        let mut stale = parcel.clone();

        parcel
            .update()
            .size(Dimensions { width: 20, height: 30 })
            .increment(Parcel::size.height, 5)
            .await?;

        assert_eq!(parcel.size, Dimensions { width: 20, height: 35 });
        assert_eq!(parcel.fresh().await?.expect("the parcel").size, parcel.size);

        parcel
            .update()
            .size(Dimensions { width: 25, height: 40 })
            .decrement(Parcel::size.height, 3)
            .await?;

        assert_eq!(parcel.size, Dimensions { width: 25, height: 37 });
        assert_eq!(parcel.fresh().await?.expect("the parcel").size, parcel.size);

        // Without an explicit assignment, arithmetic stays database-relative...
        stale.update().increment(Parcel::size.height, 2).await?;
        assert_eq!(stale.size, Dimensions { width: 10, height: 13 });
        assert_eq!(
            parcel.fresh().await?.expect("the parcel").size,
            Dimensions { width: 25, height: 39 }
        );

        let error = Parcel::create()
            .fill(OptionalParcel {
                size: laravel::validation::Sometimes::Missing,
            })
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "can't create a `Parcel` without `size_width` and `size_height`; the request left out the `Sometimes` \
             field for `size_width` and `size_height`, so declare a field that a create needs without `Sometimes`"
        );

        Ok(())
    })
    .await
}

async fn columns_structs_write_each_column(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        create_table().await?;
        let mut invoice = create!(Invoice {
            number: "A-1",
            total: usd(1500),
            paid: usd(0)
        })
        .await?;
        let euros = Money {
            amount: 200,
            currency: "EUR".to_owned(),
        };
        create!(Invoice {
            number: "A-2",
            total: euros.clone(),
            paid: usd(0)
        })
        .await?;
        let stored = db::table("invoices").filter(col("number").eq("A-1"));
        assert_eq!(stored.value::<i64>("total_amount").await?, Some(1500));
        assert_eq!(stored.value::<String>("total_currency").await?.as_deref(), Some("USD"));
        assert_eq!(stored.value::<i64>("paid_amount").await?, Some(0));

        let large = Invoice::query().filter(Invoice::total.amount.gt(1000));
        assert_eq!(large.pluck(Invoice::number).await?, ["A-1"]);
        let priced = Invoice::query().filter(Invoice::total.eq(&euros));
        assert_eq!(priced.pluck(Invoice::number).await?, ["A-2"]);
        let repriced = Invoice::query().filter(Invoice::total.ne(&euros));
        assert_eq!(repriced.pluck(Invoice::number).await?, ["A-1"]);
        let differs = Invoice::query()
            .filter(Invoice::total.ne(&usd(200)))
            .order_by(Invoice::number);
        assert_eq!(
            differs.pluck(Invoice::number).await?,
            ["A-1", "A-2"],
            "a total differs when any one of its columns does"
        );
        assert_eq!(Invoice::query().pluck(Invoice::paid.currency).await?, ["USD", "USD"]);

        update!(invoice {
            ..Payment { paid: usd(1500) }
        })
        .await?;
        assert_eq!(invoice.paid, usd(1500));
        assert_eq!(stored.value::<i64>("paid_amount").await?, Some(1500));
        assert_eq!(invoice.fresh().await?.as_ref(), Some(&invoice));

        let paid = update!(Invoice::query().filter(Invoice::total.currency.eq("EUR")) { paid: euros.clone() }).await?;
        assert_eq!(paid, 1);
        let second = Invoice::first_where(Invoice::number.eq("A-2"))
            .await?
            .expect("A-2 exists");
        assert_eq!(second.paid, euros);

        let found = Invoice::first_or_create(
            Invoice::number.eq("A-1"),
            create!(Invoice {
                total: usd(1),
                paid: usd(1),
                ..
            }),
        )
        .found_or_created()
        .await?;
        assert!(!found.was_created());
        let copy = create!(Invoice {
            number: "A-3",
            ..invoice.replicate()
        })
        .await?;
        assert_eq!((copy.total, copy.paid), (usd(1500), usd(1500)));

        assert_eq!(
            serde_json::to_value(&invoice)?,
            json!({
                "id": 1,
                "number": "A-1",
                "total": { "amount": 1500, "currency": "USD" },
                "paid": { "amount": 1500, "currency": "USD" },
            })
        );

        Ok(())
    })
    .await
}

fn emails(customers: &[Customer]) -> Vec<&str> {
    customers.iter().map(|customer| customer.email.0.as_str()).collect()
}

async fn columns_of_application_types_read_write_and_filter(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        create_table().await?;

        let mut taylor = create!(Customer {
            email: email("taylor@laravel.com"),
            backup_email: &email("otwell@example.com"),
            balance: Cents(1500),
            credit: Cents(200),
            locale: (Locale { tag: "en_US".into() }),
            plan: Plan::Pro,
            address: address("Little Rock"),
            billing_address: address("Austin"),
        })
        .await?;
        let abigail = create!(Customer::factory() {
            email: email("abigail@example.com"),
            balance: Cents(300),
        })
        .await?;
        create!(Customer::factory() {
            email: email("jess@laravel.com"),
            balance: Cents(50),
        })
        .await?;

        let found = Customer::find_or_fail(taylor.id).await?;
        assert_eq!(
            (
                &found.email,
                &found.backup_email,
                found.balance,
                found.credit,
                &found.locale,
                found.plan,
                &found.address,
                &found.billing_address,
            ),
            (
                &email("taylor@laravel.com"),
                &Some(email("otwell@example.com")),
                Cents(1500),
                Some(Cents(200)),
                &Locale { tag: "en_US".into() },
                Plan::Pro,
                &address("Little Rock"),
                &Some(address("Austin")),
            ),
            "every column reads back as it was written"
        );
        assert_eq!(
            (
                abigail.backup_email,
                abigail.credit,
                abigail.billing_address,
                abigail.plan
            ),
            (None, None, None, Plan::Free),
            "a factory leaves the nullable columns NULL"
        );

        let ordered = |filter: db::Condition| async move {
            Customer::query()
                .filter(filter)
                .order_by(Customer::balance.desc())
                .get()
                .await
        };
        let cases = [
            (
                Customer::email.eq(email("abigail@example.com")),
                vec!["abigail@example.com"],
            ),
            (
                Customer::email.ends_with("@laravel.com"),
                vec!["taylor@laravel.com", "jess@laravel.com"],
            ),
            (Customer::email.like("%IGAIL%"), vec!["abigail@example.com"]),
            (
                Customer::backup_email.eq(email("otwell@example.com")),
                vec!["taylor@laravel.com"],
            ),
            (
                Customer::backup_email.is_null(),
                vec!["abigail@example.com", "jess@laravel.com"],
            ),
            (
                Customer::balance.ge(Cents(300)),
                vec!["taylor@laravel.com", "abigail@example.com"],
            ),
            (
                Customer::balance.between(Cents(50), Cents(300)),
                vec!["abigail@example.com", "jess@laravel.com"],
            ),
            (
                Customer::balance.is_in([Cents(50), Cents(1500)]),
                vec!["taylor@laravel.com", "jess@laravel.com"],
            ),
            (
                Customer::credit.eq(None),
                vec!["abigail@example.com", "jess@laravel.com"],
            ),
            (
                Customer::locale.starts_with("en_"),
                vec!["taylor@laravel.com", "abigail@example.com", "jess@laravel.com"],
            ),
            (Customer::plan.eq(Plan::Pro), vec!["taylor@laravel.com"]),
            (!Customer::billing_address.is_null(), vec!["taylor@laravel.com"]),
        ];
        for (index, (filter, expected)) in cases.into_iter().enumerate() {
            assert_eq!(emails(&ordered(filter).await?), expected, "filter {index}");
        }
        assert_eq!(
            Customer::query()
                .order_by(Customer::balance.asc())
                .pluck(Customer::balance)
                .await?,
            [Cents(50), Cents(300), Cents(1500)],
            "pluck decodes the column's type"
        );

        update!(taylor {
            email: email("taylor@example.com"),
            backup_email: None,
            credit: Cents(0),
            plan: Plan::Free,
            address: address("Dallas"),
        })
        .await?;
        let found = Customer::find_or_fail(taylor.id).await?;
        assert_eq!(
            (
                &found.email,
                &found.backup_email,
                found.credit,
                found.plan,
                &found.address
            ),
            (&taylor.email, &None, Some(Cents(0)), Plan::Free, &address("Dallas")),
        );
        assert_eq!(found.email, email("taylor@example.com"));

        let changed =
            update!(Customer::query().filter(Customer::plan.eq(Plan::Free) & Customer::balance.lt(Cents(500))) {
                plan: Plan::Pro,
                credit: Cents(25),
            })
            .await?;
        assert_eq!(changed, 2, "a query update sets every row it matches");
        let changed = Customer::query()
            .filter(Customer::email.eq(email("jess@laravel.com")))
            .update_values(values! { balance: Cents(75), backup_email: email("jo@example.com") })
            .await?;
        assert_eq!(changed, 1);
        let jess = Customer::query()
            .filter(Customer::email.eq(email("jess@laravel.com")))
            .sole()
            .await?;
        assert_eq!(
            (jess.plan, jess.credit, jess.balance, jess.backup_email),
            (Plan::Pro, Some(Cents(25)), Cents(75), Some(email("jo@example.com"))),
        );

        let created = Customer::first_or_create(
            Customer::email.eq(email("dee@example.com")),
            create!(Customer {
                balance: Cents(0),
                locale: (Locale { tag: "fr_FR".into() }),
                plan: Plan::Free,
                address: address("Paris"),
                ..
            }),
        )
        .await?;
        assert_eq!(
            created.email,
            email("dee@example.com"),
            "the condition's newtype fills the new row"
        );
        let typed: i64 = db::table("customers")
            .filter(col("email").eq("dee@example.com"))
            .value("balance")
            .await?
            .expect("the row exists");
        assert_eq!(typed, 0, "a newtype stores its field's value");

        assert_eq!(
            serde_json::to_value(&found)?,
            json!({
                "id": found.id,
                "email": "taylor@example.com",
                "backup_email": null,
                "balance": 1500,
                "credit": 0,
                "locale": { "tag": "en_US" },
                "plan": "free",
                "address": { "city": "Dallas", "country": "US" },
                "billing_address": { "city": "Austin", "country": "US" },
            }),
            "a model serializes each column as its type does"
        );

        let mut abigail = Customer::find_or_fail(abigail.id).await?;
        update!(abigail { balance += Cents(500) }).await?;
        update!(abigail { balance -= Cents(25) }).await?;
        assert_eq!(abigail.balance, Cents(775), "`+=` and `-=` change the model");
        let changed = update!(Customer::query().filter(Customer::id.eq(abigail.id)) { balance += Cents(5) }).await?;
        assert_eq!(changed, 1);
        assert_eq!(
            Customer::find_or_fail(abigail.id).await?.balance,
            Cents(780),
            "`+=` and `-=` add and subtract in the database"
        );

        assert_eq!(
            (taylor.id, abigail.id),
            (CustomerId(1), CustomerId(2)),
            "the database assigns a newtype key"
        );
        let order = create!(Order {
            customer: &abigail,
            total: Cents(250),
        })
        .await?;
        create!(abigail.orders() { total: Cents(100) }).await?;
        assert_eq!(order.customer_id, abigail.id);
        let customers = Customer::query()
            .with(Customer::orders)
            .filter(Customer::id.is_in([taylor.id, abigail.id]))
            .order_by(Customer::id)
            .get()
            .await?;
        let totals: Vec<(CustomerId, Vec<Cents>)> = customers
            .iter()
            .map(|customer| (customer.id, customer.orders.iter().map(|order| order.total).collect()))
            .collect();
        assert_eq!(
            totals,
            [(taylor.id, vec![]), (abigail.id, vec![Cents(250), Cents(100)])],
            "a has-many loads by a newtype key"
        );
        let orders = Order::query().with(Order::customer).get().await?;
        assert!(
            orders.iter().all(|order| order.customer.id == abigail.id),
            "a belongs-to loads by a newtype key"
        );
        assert_eq!(
            Customer::query().has(Customer::orders).pluck(Customer::id).await?,
            [abigail.id]
        );
        assert_eq!(Customer::find_many([taylor.id, abigail.id]).await?.len(), 2);

        let customers = Customer::query()
            .with_sum(Customer::orders, Order::total)
            .with_max(Customer::orders, Order::total)
            .filter(Customer::id.is_in([taylor.id, abigail.id]))
            .order_by(Customer::id)
            .get()
            .await?;
        let aggregates: Vec<(i64, Option<Cents>)> = customers
            .iter()
            .map(|customer| (customer.orders.sum(Order::total), customer.orders.max(Order::total)))
            .collect();
        assert_eq!(
            aggregates,
            [(0, None), (350, Some(Cents(250)))],
            "a newtype sums as its field and picks as itself"
        );

        Ok(())
    })
    .await
}

async fn requests_validate_and_fill_columns_of_application_types(app: Application) -> laravel::Result<()> {
    app.scope(async || create_table().await).await?;
    let body = |address: &str| {
        json!({
            "email": address,
            "balance": 1200,
            "locale": { "tag": "en_GB" },
            "plan": "pro",
            "address": { "city": "London", "country": "GB" },
        })
    };

    app.post("/customers")
        .json(body("taylor@laravel.com"))
        .await
        .assert_ok()
        .assert_json_path("email", "taylor@laravel.com")
        .assert_json_path("plan", "pro")
        .assert_json_path("address.city", "London");
    app.post("/customers")
        .json(body("taylor@laravel.com"))
        .await
        .assert_unprocessable()
        .assert_json_path("errors", json!({ "email": ["The email has already been taken."] }));
    app.get("/customers/1")
        .await
        .assert_ok()
        .assert_see("taylor@laravel.com");
    app.get("/customers/2").await.assert_not_found();
    app.post("/customers")
        .json(body("taylor"))
        .await
        .assert_unprocessable()
        .assert_json_path("errors", json!({ "email": ["The email field is invalid."] }));
    app.post("/customers")
        .json(json!({
            "email": "abigail@laravel.com",
            "balance": 0,
            "locale": { "tag": "en_US" },
            "plan": "free",
            "address": { "city": "London", "country": "GBR" },
        }))
        .await
        .assert_unprocessable()
        .assert_json_path(
            "errors",
            json!({ "address.country": ["The address.country field must not be greater than 2 characters."] }),
        );

    Ok(())
}

on_each_database! {
    columns_of_application_types_read_write_and_filter => "laravel_column_types",
    requests_validate_and_fill_columns_of_application_types => "laravel_column_requests",
    columns_structs_write_each_column => "laravel_column_structs",
    column_conditions_preserve_tenant_isolation_in_nested_groups => "laravel_column_tenant_isolation",
}

#[tokio::test]
async fn typed_columns_support_json_temporal_distinct_and_vector_helpers() -> laravel::Result<()> {
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize, db::Json)]
    struct Preferences {
        theme: String,
        languages: Vec<String>,
    }

    #[model(table = "column_symmetry_users")]
    struct SymUser {
        id: i64,
        name: String,
        team_id: Option<i64>,
        preferences: Preferences,
        roles: db::Json<Vec<String>>,
        created_at: laravel::time::Timestamp,
    }

    #[model(table = "column_symmetry_docs")]
    struct SymDoc {
        id: i64,
        embedding: Option<db::Vector>,
    }

    // SQLite doesn't execute vector distance, so verify the column helper compiles...
    let _distance = SymDoc::embedding.cosine_distance([0.1, 0.2, 0.3]);

    let app = laravel::Application::configure()
        .replace_env(laravel::config::Env::from_iter([("DATABASE_URL", "sqlite::memory:")]))
        .create();

    app.scope(async || -> laravel::Result<()> {
        db::default_connection()?
            .schema()
            .create("column_symmetry_users", |table| {
                table.id();
                table.string("name");
                table.integer("team_id").nullable();
                table.json("preferences");
                table.json("roles");
                table.timestamp("created_at");
            })
            .await?;

        let y2026: laravel::time::Timestamp = "2026-06-15T14:30:00Z".parse()?;
        let y2025: laravel::time::Timestamp = "2025-01-10T08:00:00Z".parse()?;

        SymUser::create()
            .name("Taylor")
            .team_id(Some(1))
            .preferences(Preferences {
                theme: "dark".into(),
                languages: vec!["rust".into(), "go".into()],
            })
            .roles(db::Json(vec!["admin".into(), "editor".into()]))
            .created_at(y2026)
            .await?;
        SymUser::create()
            .name("Abigail")
            .team_id(None::<i64>)
            .preferences(Preferences {
                theme: "light".into(),
                languages: vec!["rust".into()],
            })
            .roles(db::Json(vec!["viewer".into()]))
            .created_at(y2025)
            .await?;

        let dark: Vec<String> = SymUser::query()
            .filter(SymUser::preferences.path("theme").eq("dark"))
            .pluck(SymUser::name)
            .await?;
        assert_eq!(dark, vec!["Taylor"]);

        let multi_lang: Vec<String> = SymUser::query()
            .filter(SymUser::preferences.path("languages").json_length().gt(1))
            .pluck(SymUser::name)
            .await?;
        assert_eq!(multi_lang, vec!["Taylor"]);

        let admins: Vec<String> = SymUser::query()
            .filter(SymUser::roles.json_contains("admin"))
            .pluck(SymUser::name)
            .await?;
        assert_eq!(admins, vec!["Taylor"]);

        let two_roles: Vec<String> = SymUser::query()
            .filter(SymUser::roles.json_length().eq(2))
            .pluck(SymUser::name)
            .await?;
        assert_eq!(two_roles, vec!["Taylor"]);

        let not_team_1: Vec<String> = SymUser::query()
            .filter(SymUser::team_id.is_distinct_from(1))
            .pluck(SymUser::name)
            .await?;
        assert_eq!(not_team_1, vec!["Abigail"]);

        let in_2026: Vec<String> = SymUser::query()
            .filter(
                SymUser::created_at.year().eq(2026)
                    & SymUser::created_at.month().eq(6)
                    & SymUser::created_at.day().eq(15),
            )
            .pluck(SymUser::name)
            .await?;
        assert_eq!(in_2026, vec!["Taylor"]);

        let by_date: Vec<String> = SymUser::query()
            .filter(SymUser::created_at.date().eq("2025-01-10"))
            .pluck(SymUser::name)
            .await?;
        assert_eq!(by_date, vec!["Abigail"]);

        let by_time: Vec<String> = SymUser::query()
            .filter(SymUser::created_at.time().eq("14:30:00"))
            .pluck(SymUser::name)
            .await?;
        assert_eq!(by_time, vec!["Taylor"]);

        Ok(())
    })
    .await
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, db::Json)]
struct NotificationPrefs {
    email: Option<bool>,
    sms: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, db::Json)]
struct TenantPrefs {
    theme: String,
    notifications: NotificationPrefs,
    languages: Vec<String>,
}

#[model(table = "tenant_isolation_users")]
struct TenantUser {
    id: i64,
    tenant_id: i64,
    name: String,
    team_id: Option<i64>,
    preferences: TenantPrefs,
    roles: db::Json<Vec<String>>,
    created_at: laravel::time::Timestamp,
}

async fn column_conditions_preserve_tenant_isolation_in_nested_groups(app: Application) -> laravel::Result<()> {
    app.scope(async || -> laravel::Result<()> {
        db::default_connection()?
            .schema()
            .create("tenant_isolation_users", |table| {
                table.id();
                table.big_integer("tenant_id");
                table.string("name");
                table.big_integer("team_id").nullable();
                table.json("preferences");
                table.json("roles");
                table.timestamp("created_at");
            })
            .await?;

        let t1: laravel::time::Timestamp = "2026-06-15T14:30:00Z".parse()?;
        let t2: laravel::time::Timestamp = "2026-01-10T08:00:00Z".parse()?;
        let t3: laravel::time::Timestamp = "2025-12-31T23:00:00Z".parse()?;

        let seed = [
            (
                1,
                "100% Alice",
                Some(10),
                "high_dark",
                Some(true),
                true,
                vec!["rust", "go"],
                vec!["admin", "editor"],
                t1,
            ),
            (
                1,
                "Bob_dev",
                None,
                "light",
                None,
                false,
                vec!["php"],
                vec!["viewer"],
                t2,
            ),
            (
                1,
                "Carol_old",
                Some(20),
                "solarized_dark",
                Some(false),
                true,
                vec!["rust"],
                vec!["editor"],
                t3,
            ),
            (
                1,
                "bot_spammer",
                Some(10),
                "light",
                Some(false),
                false,
                vec!["js"],
                vec!["banned", "spam"],
                t1,
            ),
            // Tenant 2 rows match every OR and negation branch below to catch unparenthesized scopes...
            (
                2,
                "100% Eve",
                Some(10),
                "high_dark",
                Some(true),
                true,
                vec!["rust", "go"],
                vec!["admin", "editor"],
                t1,
            ),
            (
                2,
                "Mallory_dev",
                None,
                "solarized_dark",
                None,
                false,
                vec!["rust"],
                vec!["viewer"],
                t2,
            ),
            (
                2,
                "Trent_old",
                Some(20),
                "high_dark",
                Some(true),
                true,
                vec!["rust"],
                vec!["admin", "editor"],
                t3,
            ),
        ];

        for (tenant_id, name, team_id, theme, email, sms, languages, roles, created_at) in seed {
            TenantUser::create()
                .tenant_id(tenant_id)
                .name(name)
                .team_id(team_id)
                .preferences(TenantPrefs {
                    theme: theme.into(),
                    notifications: NotificationPrefs { email, sms },
                    languages: languages.into_iter().map(String::from).collect(),
                })
                .roles(db::Json(roles.into_iter().map(String::from).collect()))
                .created_at(created_at)
                .await?;
        }

        let wide_or: Vec<String> = TenantUser::query()
            .filter(TenantUser::tenant_id.eq(1))
            .filter(
                TenantUser::roles.json_contains(["admin", "editor"])
                    | TenantUser::preferences.path("notifications->email").is_null()
                    | TenantUser::team_id.is_distinct_from(10)
                    | TenantUser::name.starts_with("100%"),
            )
            .order_by(TenantUser::name.asc())
            .pluck(TenantUser::name)
            .await?;
        assert_eq!(wide_or, vec!["100% Alice", "Bob_dev", "Carol_old"]);

        let reversed: Vec<String> = TenantUser::query()
            .filter(
                TenantUser::roles.json_contains(["admin", "editor"])
                    | TenantUser::preferences.path("theme").ends_with("_dark")
                    | TenantUser::preferences.path("languages[0]").eq("rust"),
            )
            .filter(TenantUser::tenant_id.eq(1))
            .order_by(TenantUser::name.asc())
            .pluck(TenantUser::name)
            .await?;
        assert_eq!(reversed, vec!["100% Alice", "Carol_old"]);

        let negated: Vec<String> = TenantUser::query()
            .filter(TenantUser::tenant_id.eq(1))
            .filter(
                !(TenantUser::name.starts_with("bot_") | TenantUser::roles.json_contains(["banned", "spam"]))
                    & !TenantUser::roles.json_contains(["admin", "editor"]),
            )
            .order_by(TenantUser::name.asc())
            .pluck(TenantUser::name)
            .await?;
        assert_eq!(negated, vec!["Bob_dev", "Carol_old"]);

        let deeply_nested: Vec<String> = TenantUser::query()
            .filter(
                TenantUser::tenant_id.eq(1)
                    & ((TenantUser::created_at.year().eq(2026) & TenantUser::created_at.month().ge(6))
                        | (!TenantUser::team_id.is_distinct_from(20)
                            & (TenantUser::preferences.path("languages").json_length().ge(1)
                                & TenantUser::preferences.path("notifications->sms").json_has_key()))
                        | (TenantUser::team_id.is_distinct_from(10)
                            & TenantUser::created_at
                                .date()
                                .eq(laravel::time::civil::date(2026, 1, 10)))),
            )
            .filter(!(TenantUser::roles.path("[0]").eq("banned") | TenantUser::name.contains("spam")))
            .order_by(TenantUser::name.asc())
            .pluck(TenantUser::name)
            .await?;
        assert_eq!(deeply_nested, vec!["100% Alice", "Bob_dev", "Carol_old"]);

        let dynamic: Vec<String> = TenantUser::query()
            .filter(db::all([
                Some(TenantUser::tenant_id.eq(1)),
                None,
                Some(db::any([
                    Some(
                        !!TenantUser::team_id.is_distinct_from(10)
                            & !TenantUser::preferences.path("notifications->email").is_null(),
                    ),
                    None,
                    Some(
                        TenantUser::name.contains("100%")
                            & TenantUser::preferences.path("notifications->email").eq(true),
                    ),
                ])),
            ]))
            .order_by(TenantUser::name.asc())
            .pluck(TenantUser::name)
            .await?;
        assert_eq!(dynamic, vec!["100% Alice", "Carol_old"]);

        let deleted = TenantUser::query()
            .filter(TenantUser::name.ends_with("_old") | TenantUser::roles.json_contains(["banned", "spam"]))
            .filter(TenantUser::tenant_id.eq(1))
            .delete()
            .await?;
        assert_eq!(deleted, 2);

        let tenant2_remaining: Vec<String> = TenantUser::query()
            .filter(TenantUser::tenant_id.eq(2))
            .order_by(TenantUser::name.asc())
            .pluck(TenantUser::name)
            .await?;
        assert_eq!(tenant2_remaining, vec!["100% Eve", "Mallory_dev", "Trent_old"]);

        Ok(())
    })
    .await
}

#[tokio::test]
async fn fill_structs_fill_json_columns_with_the_values_they_wrap() -> laravel::Result<()> {
    use std::collections::BTreeMap;

    #[model(table = "fill_json_kits")]
    struct Kit {
        id: i64,
        tags: db::Json<Vec<String>>,
        specs: db::Json<BTreeMap<String, String>>,
        notes: Option<db::Json<Vec<String>>>,
    }

    // A form sends lists and maps as `Vec` and `BTreeMap`, which `each(..)` validates...
    #[laravel::input(fills = Kit)]
    #[validate(anyone)]
    struct StoreKit {
        #[validate(each(max_length(10)))]
        tags: Vec<String>,
        specs: BTreeMap<String, String>,
        notes: Option<Vec<String>>,
    }

    let app = laravel::Application::configure()
        .replace_env(laravel::config::Env::from_iter([("DATABASE_URL", "sqlite::memory:")]))
        .create();

    app.scope(async || -> laravel::Result<()> {
        db::default_connection()?
            .schema()
            .create("fill_json_kits", |table| {
                table.id();
                table.json("tags");
                table.json("specs");
                table.json("notes").nullable();
            })
            .await?;

        let input = StoreKit {
            tags: vec!["rope".into(), "knot".into()],
            specs: BTreeMap::from([("colour".to_owned(), "red".to_owned())]),
            notes: Some(vec!["dry".into()]),
        };
        let kit = create!(Kit { ..input }).await?;
        assert_eq!(kit.tags, db::Json(vec!["rope".to_owned(), "knot".to_owned()]));
        assert_eq!(kit.specs.0.get("colour").map(String::as_str), Some("red"));
        assert_eq!(kit.notes, Some(db::Json(vec!["dry".to_owned()])));

        let mut kit = Kit::find(kit.id).await?.expect("the kit");
        assert_eq!(kit.tags.0, ["rope", "knot"]);

        kit.update()
            .tags(vec!["chain".to_owned()])
            .notes(vec!["wet".to_owned()])
            .await?;
        assert_eq!(kit.tags.0, ["chain"]);
        assert_eq!(kit.notes, Some(db::Json(vec!["wet".to_owned()])));

        let borrowed_tags = vec!["belay".to_owned()];
        let borrowed_notes = Some(vec!["checked".to_owned()]);
        kit.update().tags(&borrowed_tags).notes(&borrowed_tags).await?;
        assert_eq!(kit.tags.0, ["belay"]);
        assert_eq!(kit.notes, Some(db::Json(vec!["belay".to_owned()])));

        kit.update().notes(borrowed_notes.as_ref()).await?;
        assert_eq!(kit.notes, Some(db::Json(vec!["checked".to_owned()])));

        kit.update().notes(None::<Vec<String>>).await?;
        let kit = Kit::find(kit.id).await?.expect("the kit");
        assert_eq!(kit.tags.0, ["belay"]);
        assert_eq!(kit.notes, None);

        let wrapped = db::Json(vec!["anchor".to_owned()]);
        let mut kit = Kit::create()
            .tags(db::Json(vec!["anchor".to_owned()]))
            .specs(BTreeMap::new())
            .notes(Some(&wrapped))
            .await?;
        assert_eq!(kit.tags.0, ["anchor"]);
        assert_eq!(kit.notes, Some(db::Json(vec!["anchor".to_owned()])));

        kit.update().tags(&wrapped).await?;
        assert_eq!(kit.tags.0, ["anchor"]);

        update!(kit { notes: None }).await?;
        assert_eq!(kit.notes, None);
        Ok(())
    })
    .await
}
