use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use laravel::auth::{Authenticated, RememberToken, UserProvider};
use laravel::config::Section;
use laravel::container::Inject;
use laravel::feature::{self, FeatureStore, HasFeatures, RequireFeature, ScopeKey, StoredValues, flag};
use laravel::foundation::ApplicationBuilder;
use laravel::hash::PasswordHash;
use laravel::http::{Json, NoContent, Request, StatusCode, header};
use laravel::routing::Params;
use laravel::testing::{MakesConsoleRequests, MakesHttpRequests};
use laravel::{Application, OrAbort};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Member {
    pub(crate) id: u64,
}

impl HasFeatures for Member {
    fn feature_key(&self) -> ScopeKey {
        ScopeKey::new("members", self.id)
    }
}

pub struct Team {
    id: u64,
}

impl HasFeatures for Team {
    fn feature_key(&self) -> ScopeKey {
        ScopeKey::new("teams", self.id)
    }
}

/// How many times this application ran a feature's function.
#[derive(Default)]
pub(crate) struct Resolutions(AtomicUsize);

async fn resolution() -> laravel::Result<usize> {
    Ok(laravel::resolve::<Resolutions>()
        .await?
        .0
        .fetch_add(1, Ordering::SeqCst)
        + 1)
}

#[flag]
pub(crate) async fn new_api(member: &Member) -> laravel::Result<bool> {
    resolution().await?;
    Ok(member.id.is_multiple_of(2))
}

#[flag]
async fn holiday_banner(member: Option<&Member>) -> laravel::Result<bool> {
    resolution().await?;
    Ok(member.is_none())
}

#[flag]
async fn maintenance_banner() -> laravel::Result<bool> {
    resolution().await?;
    Ok(true)
}

#[flag]
fn announcement() -> Option<String> {
    None
}

#[flag(name = "upload-limit")]
fn upload_limit(flags: Section<Flags>) -> Option<u32> {
    flags.read_only.then_some(25)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ButtonColor {
    BlueSapphire,
    SeafoamGreen,
    TartOrange,
}

#[flag(name = "purchase-button")]
pub(crate) async fn purchase_button(member: &Member) -> laravel::Result<Option<ButtonColor>> {
    resolution().await?;
    Ok((member.id != 7).then_some(ButtonColor::SeafoamGreen))
}

#[flag(before = checkout_paused)]
fn new_checkout(_member: &Member) -> bool {
    true
}

fn checkout_paused(member: &Member) -> Option<bool> {
    laravel::context::get::<bool>("checkout-paused")?.then_some(member.id == 1)
}

#[flag]
fn billing_v2(team: &Team) -> bool {
    team.id == 1
}

pub struct Organization {
    id: u64,
}

impl HasFeatures for Organization {
    fn feature_key(&self) -> ScopeKey {
        ScopeKey::new("organizations", self.id)
    }
}

struct Plans {
    enterprise: Vec<u64>,
}

/// How many times this application built a `Plans`.
#[derive(Default)]
struct PlansBuilt(AtomicUsize);

struct Directory;

struct Flags {
    read_only: bool,
}

#[flag]
async fn enterprise_billing(organization: &Organization, plans: Inject<Plans>) -> bool {
    plans.enterprise.contains(&organization.id)
}

#[flag]
fn single_sign_on(_organization: &Organization, _directory: Inject<Directory>) -> bool {
    true
}

#[flag]
fn read_only(flags: Section<Flags>) -> bool {
    flags.read_only
}

#[flag]
pub(crate) async fn ticket(_member: &Member) -> laravel::Result<Option<usize>> {
    let number = resolution().await?;
    tokio::time::sleep(Duration::from_millis(20)).await;
    Ok(Some(number))
}

#[derive(Clone, Debug, laravel::auth::Authenticatable)]
pub(crate) struct Customer {
    pub(crate) id: u64,
    password: Option<PasswordHash>,
    remember_token: Option<RememberToken>,
}

pub(crate) fn customer(id: u64) -> Customer {
    Customer {
        id,
        password: None,
        remember_token: None,
    }
}

struct Customers;

impl UserProvider for Customers {
    type User = Customer;

    async fn find(&self, id: &u64) -> laravel::Result<Option<Customer>> {
        Ok(Some(customer(*id)))
    }

    async fn find_for_login(&self, _: &str) -> laravel::Result<Option<Customer>> {
        Ok(None)
    }

    async fn update_password(&self, _: &Customer, _: &PasswordHash) -> laravel::Result<()> {
        Ok(())
    }

    async fn update_remember_token(&self, _: &Customer, _: &str) -> laravel::Result<()> {
        Ok(())
    }
}

#[flag]
pub(crate) fn early_access(customer: &Customer) -> bool {
    customer.id == 1
}

#[flag]
fn welcome_tour(customer: Option<&Customer>) -> bool {
    customer.is_none()
}

#[flag(name = "checkout-color")]
fn checkout_color(customer: &Customer) -> Option<ButtonColor> {
    (customer.id == 1).then_some(ButtonColor::TartOrange)
}

async fn show_new_api(request: Request) -> laravel::Result<String> {
    let member = request
        .header("x-member")
        .and_then(|id| id.parse().ok())
        .map(|id| Member { id });
    let features = match &member {
        Some(member) => member.features(),
        None => feature::guest::<Member>(),
    };

    Ok(features.active(new_api).await?.to_string())
}

async fn show_early_access(Authenticated(customer): Authenticated<Customer>) -> laravel::Result<String> {
    Ok(customer.features().active(early_access).await?.to_string())
}

#[derive(Deserialize, laravel::validation::Validate)]
struct FlagChange {
    value: Option<serde_json::Value>,
}

async fn update_flag(
    Params((member, name)): Params<(u64, String)>,
    Json(change): Json<FlagChange>,
) -> laravel::Result<NoContent> {
    let member = Member { id: member };
    let flag = feature::find(&name).or_abort(404)?;

    match change.value {
        Some(value) => member.features().activate_with(flag, value).await?,
        None => member.features().deactivate(flag).await?,
    }

    Ok(NoContent)
}

async fn servers() -> &'static str {
    "servers"
}

pub(crate) fn configure() -> ApplicationBuilder {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_services(|services| {
            services.instance(Resolutions::default());
            services.instance(Customers);
            services.instance(PlansBuilt::default());
            services.bind(|container| async move {
                container
                    .resolve::<PlansBuilt>()
                    .await?
                    .0
                    .fetch_add(1, Ordering::SeqCst);
                Ok(Plans { enterprise: vec![1] })
            });
        })
        .with_config(|config, _| {
            config.set(Flags { read_only: true });
        })
        .with_auth(|auth, _| {
            auth.session::<Customers>();
        })
        .with_routing(|routing, _| {
            routing.api(|route| {
                route.get("/new-api", show_new_api);
                route.put("/members/{member}/flags/{name}", update_flag);
            });
            routing.web(|route| {
                route.get("/early-access", show_early_access);
                route
                    .get("/servers", servers)
                    .middleware(RequireFeature::new(early_access))
                    .middleware(RequireFeature::new(maintenance_banner));
                route
                    .get("/tour", servers)
                    .middleware(RequireFeature::new(welcome_tour));
                route
                    .post("/early", servers)
                    .middleware(RequireFeature::new(early_access).otherwise(not_early));
            });
        })
}

async fn not_early(plans: Inject<Plans>, request: Request) -> (StatusCode, String) {
    let plan = request.header("x-plan").unwrap_or("none");
    (
        StatusCode::PAYMENT_REQUIRED,
        format!("upgrade from {plan}, {} plans", plans.enterprise.len()),
    )
}

fn app() -> Application {
    configure().create()
}

pub(crate) async fn resolutions(app: &Application) -> usize {
    app.resolve::<Resolutions>().await.0.load(Ordering::SeqCst)
}

#[tokio::test]
async fn the_first_value_is_stored_and_reused_across_requests() {
    let app = app();

    for (member, expected) in [("2", "true"), ("2", "true"), ("3", "false"), ("3", "false")] {
        app.get("/api/new-api")
            .header("x-member", member)
            .await
            .assert_ok()
            .assert_see(expected);
    }

    assert_eq!(resolutions(&app).await, 2, "one resolution per member");
}

#[tokio::test]
async fn guests_have_scoped_features_inactive_without_running_them() -> laravel::Result<()> {
    let app = app();

    app.get("/api/new-api").await.assert_ok().assert_see("false");
    let (color, holiday) = app
        .scope(async || {
            let guest = feature::guest::<Member>();
            Ok::<_, laravel::Error>((guest.value(purchase_button).await?, guest.active(holiday_banner).await?))
        })
        .await?;

    assert_eq!(color, None);
    assert!(holiday, "a feature that takes `Option<&Member>` runs for guests");
    assert_eq!(resolutions(&app).await, 1, "only the guest-aware feature ran");
    assert!(
        !app.scope(async || Member { id: 4 }.features().active(holiday_banner).await)
            .await?,
        "members keep their own value"
    );

    app.scope(async || feature::guest::<Member>().deactivate(holiday_banner).await)
        .await?;
    assert!(
        !app.scope(async || feature::guest::<Member>().active(holiday_banner).await)
            .await?,
        "every guest shares one stored value"
    );

    let error = app
        .scope(async || feature::guest::<Member>().activate(new_api).await)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("can't change the `new_api` feature for a guest"),
        "{error}"
    );

    Ok(())
}

#[tokio::test]
async fn application_wide_features_have_one_value() -> laravel::Result<()> {
    let app = app();

    for _ in 0..3 {
        assert!(app.scope(async || feature::active(maintenance_banner).await).await?);
    }
    assert_eq!(resolutions(&app).await, 1);

    app.scope(async || feature::deactivate(maintenance_banner).await)
        .await?;
    assert!(!app.scope(async || feature::value(maintenance_banner).await).await?);

    app.scope(async || feature::forget(maintenance_banner).await).await?;
    assert!(app.scope(async || feature::active(maintenance_banner).await).await?);
    assert_eq!(resolutions(&app).await, 2, "a forgotten feature resolves again");

    Ok(())
}

#[tokio::test]
async fn rich_values_round_trip_and_none_is_inactive() -> laravel::Result<()> {
    let app = app();

    let (color, active) = app
        .scope(async || {
            let member = Member { id: 1 };
            Ok::<_, laravel::Error>((
                member.features().value(purchase_button).await?,
                member.features().active(purchase_button).await?,
            ))
        })
        .await?;
    assert_eq!(color, Some(ButtonColor::SeafoamGreen));
    assert!(active);

    let fresh = app
        .scope(async || Member { id: 1 }.features().value(purchase_button).await)
        .await?;
    assert_eq!(
        fresh,
        Some(ButtonColor::SeafoamGreen),
        "a new context reads the stored value"
    );

    assert!(
        !app.scope(async || Member { id: 7 }.features().active(purchase_button).await)
            .await?
    );
    assert_eq!(
        app.scope(async || Member { id: 7 }.features().value(purchase_button).await)
            .await?,
        None
    );
    assert_eq!(resolutions(&app).await, 2);

    Ok(())
}

#[tokio::test]
async fn before_hooks_override_the_stored_value_or_fall_through() -> laravel::Result<()> {
    let app = app();

    assert!(
        app.scope(async || Member { id: 2 }.features().active(new_checkout).await)
            .await?
    );

    let paused = async |id| {
        app.scope(async || {
            laravel::context::add("checkout-paused", true);
            Member { id }.features().active(new_checkout).await
        })
        .await
    };
    assert!(!paused(2).await?, "the hook overrides the stored `true`");
    assert!(paused(1).await?);

    assert!(
        app.scope(async || Member { id: 2 }.features().active(new_checkout).await)
            .await?,
        "the stored value outlives the hook"
    );

    Ok(())
}

#[tokio::test]
async fn activation_snapshots_borrowed_typed_and_dynamic_values() -> laravel::Result<()> {
    let app = app();
    app.scope(async || {
        let member = Member { id: 1 };
        member
            .features()
            .activate_with(purchase_button, &ButtonColor::BlueSapphire)
            .await?;
        assert_eq!(
            member.features().value(purchase_button).await?,
            Some(ButtonColor::BlueSapphire)
        );

        let color = ButtonColor::TartOrange;
        feature::everyone().activate_with(purchase_button, &color).await?;
        assert_eq!(
            member.features().value(purchase_button).await?,
            Some(ButtonColor::TartOrange)
        );

        let mut text = "Scheduled maintenance".to_owned();
        feature::activate_with(announcement, &text).await?;
        text.clear();
        assert_eq!(
            feature::value(announcement).await?,
            Some("Scheduled maintenance".to_owned())
        );
        feature::activate_with(flag("announcement"), &json!("All clear")).await?;
        assert_eq!(feature::value(announcement).await?, Some("All clear".to_owned()));
        feature::everyone()
            .activate_with(flag("announcement"), &json!("Updated"))
            .await?;
        assert_eq!(feature::value(announcement).await?, Some("Updated".to_owned()));
        Ok::<_, laravel::Error>(())
    })
    .await?;

    assert_eq!(
        app.scope(async || Member { id: 1 }.features().value(purchase_button).await)
            .await?,
        Some(ButtonColor::TartOrange)
    );
    Ok(())
}

#[tokio::test]
async fn activate_deactivate_and_forget_change_the_stored_value() -> laravel::Result<()> {
    let app = app();

    app.scope(async || {
        let member = Member { id: 3 };
        assert!(!member.features().active(new_api).await?);
        member.features().activate(new_api).await?;
        assert!(member.features().active(new_api).await?, "writes update this context");
        Ok::<_, laravel::Error>(())
    })
    .await?;
    assert!(
        app.scope(async || Member { id: 3 }.features().active(new_api).await)
            .await?
    );

    app.scope(async || {
        Member { id: 1 }
            .features()
            .activate_with(purchase_button, ButtonColor::TartOrange)
            .await
    })
    .await?;
    assert_eq!(
        app.scope(async || Member { id: 1 }.features().value(purchase_button).await)
            .await?,
        Some(ButtonColor::TartOrange)
    );

    app.scope(async || {
        let member = Member { id: 1 };
        member.features().deactivate(purchase_button).await?;
        assert_eq!(member.features().value(purchase_button).await?, None);
        member.features().forget(purchase_button).await
    })
    .await?;
    assert_eq!(
        app.scope(async || Member { id: 1 }.features().value(purchase_button).await)
            .await?,
        Some(ButtonColor::SeafoamGreen),
        "a forgotten feature resolves again"
    );
    assert_eq!(resolutions(&app).await, 2);

    Ok(())
}

#[tokio::test]
async fn everyone_changes_only_stored_values_and_forget_purges() -> laravel::Result<()> {
    let app = app();
    let active = async |id| app.scope(async || Member { id }.features().active(new_api).await).await;

    for id in [1, 3] {
        assert!(!active(id).await?);
    }
    app.scope(async || {
        let member = Member { id: 1 };
        assert!(!member.features().active(new_api).await?);
        feature::everyone().activate(new_api).await?;
        assert!(
            member.features().active(new_api).await?,
            "the context's memo is dropped"
        );
        Ok::<_, laravel::Error>(())
    })
    .await?;

    assert!(active(3).await?);
    assert!(!active(5).await?, "scopes without a stored value still resolve");
    assert_eq!(resolutions(&app).await, 3);

    app.scope(async || feature::everyone().forget(new_api).await).await?;
    assert!(!active(3).await?);
    assert_eq!(resolutions(&app).await, 4, "every scope resolves again");

    Ok(())
}

#[tokio::test]
async fn loading_fills_the_memo_so_later_checks_skip_the_store() -> laravel::Result<()> {
    let app = app();
    let members: Vec<Member> = (1..=3).map(|id| Member { id }).collect();
    app.scope(async || Member { id: 2 }.features().active(new_api).await)
        .await?;

    app.scope(async || {
        feature::load(new_api, &members).await?;
        assert_eq!(
            resolutions(&app).await,
            3,
            "stored values are read, missing ones resolved"
        );

        app.scope(async || feature::everyone().forget(new_api).await).await?;
        for member in &members {
            assert_eq!(member.features().active(new_api).await?, member.id == 2);
        }
        assert_eq!(resolutions(&app).await, 3, "checks after loading don't resolve again");
        Ok::<_, laravel::Error>(())
    })
    .await
}

#[tokio::test]
async fn loading_respects_fakes_before_hooks_and_duplicate_scopes() -> laravel::Result<()> {
    let store = SharedStore::default();
    let app = app_with_shared_store(&store, "shared");
    let members = [Member { id: 1 }, Member { id: 1 }, Member { id: 2 }];

    app.scope(async || feature::load(new_api, &members).await).await?;
    assert_eq!(resolutions(&app).await, 2, "duplicate scopes resolve once");
    app.scope(async || feature::load(new_api, &members).await).await?;
    assert_eq!(resolutions(&app).await, 2, "stored duplicate scopes don't re-resolve");

    app.scope(async || {
        laravel::context::add("checkout-paused", true);
        feature::load(new_checkout, &members).await
    })
    .await?;
    assert_eq!(store.value("new_checkout", 1), None, "before hook skipped the store");
    assert_eq!(store.value("new_checkout", 2), None, "before hook skipped the store");

    let fresh = [Member { id: 10 }, Member { id: 11 }];
    app.scope(async || {
        feature::fake(purchase_button, Some(ButtonColor::TartOrange));
        feature::load(purchase_button, &fresh).await?;
        feature::fake_using(purchase_button, |_| None);
        feature::load(purchase_button, &fresh).await
    })
    .await?;
    assert_eq!(resolutions(&app).await, 2, "fakes don't run the resolver");
    assert_eq!(store.value("purchase-button", 10), None, "fakes don't write the store");
    assert_eq!(store.value("purchase-button", 11), None, "fakes don't write the store");

    Ok(())
}

#[tokio::test]
async fn all_lists_the_features_of_one_scope_type_by_stored_name() -> laravel::Result<()> {
    let app = app();

    let member = app.scope(async || Member { id: 2 }.features().all().await).await?;
    assert_eq!(
        serde_json::Value::Object(member),
        json!({
            "holiday_banner": false,
            "new_api": true,
            "new_checkout": true,
            "purchase-button": "seafoam-green",
            "ticket": 4,
        })
    );

    let team = app.scope(async || Team { id: 2 }.features().all().await).await?;
    assert_eq!(serde_json::Value::Object(team), json!({ "billing_v2": false }));
    let application = app.scope(async || feature::all().await).await?;
    assert_eq!(
        serde_json::Value::Object(application),
        json!({ "announcement": false, "maintenance_banner": true, "read_only": true, "upload-limit": 25 })
    );
    let guest = app.scope(async || feature::guest::<Customer>().all().await).await?;
    assert_eq!(
        serde_json::Value::Object(guest),
        json!({ "checkout-color": false, "early_access": false, "welcome_tour": true })
    );

    Ok(())
}

#[tokio::test]
async fn users_have_features_without_scope_code() {
    let app = app();

    app.get("/early-access")
        .acting_as(&customer(1))
        .await
        .assert_see("true");
    app.get("/early-access")
        .acting_as(&customer(2))
        .await
        .assert_see("false");
}

#[derive(Clone, laravel::auth::Authenticatable)]
struct Admin {
    id: String,
    password: Option<PasswordHash>,
    remember_token: Option<RememberToken>,
}

#[test]
fn a_users_key_holds_its_id_as_written() {
    let admin = Admin {
        id: "ops".to_owned(),
        password: None,
        remember_token: None,
    };

    assert_eq!(admin.feature_key().as_str(), "Admin|ops");
}

#[tokio::test]
async fn require_feature_answers_400_unless_every_feature_is_active() {
    let app = app();

    app.get("/servers")
        .acting_as(&customer(1))
        .await
        .assert_ok()
        .assert_see("servers");
    app.get("/servers")
        .acting_as(&customer(2))
        .await
        .assert_status(400)
        .assert_see("Bad Request");
    app.get("/servers").await.assert_status(400);

    app.get("/tour").await.assert_ok();
    app.get("/tour")
        .acting_as(&customer(1))
        .header("accept", "application/json")
        .await
        .assert_status(400)
        .assert_json(json!({ "message": "The `welcome_tour` feature isn't active." }));

    app.scope(async || feature::deactivate(maintenance_banner).await)
        .await
        .unwrap();
    app.get("/servers")
        .acting_as(&customer(1))
        .header("accept", "application/json")
        .await
        .assert_status(400)
        .assert_json(json!({ "message": "The `maintenance_banner` feature isn't active." }));
}

#[tokio::test]
async fn require_feature_can_respond_with_a_handler_instead() {
    let app = app();

    app.post("/early")
        .acting_as(&customer(1))
        .header("x-plan", "basic")
        .await
        .assert_ok()
        .assert_see("servers");
    app.post("/early")
        .acting_as(&customer(2))
        .header("x-plan", "basic")
        .await
        .assert_status(402)
        .assert_see("upgrade from basic, 1 plans");
    app.post("/early").header("x-plan", "guest").await.assert_status(402);
}

#[tokio::test]
async fn injected_services_are_resolved_only_when_the_function_runs() -> laravel::Result<()> {
    let app = app();
    let enterprise = async |id| {
        app.scope(async || Organization { id }.features().active(enterprise_billing).await)
            .await
    };
    let plans_built = async || app.resolve::<PlansBuilt>().await.0.load(Ordering::SeqCst);

    assert!(enterprise(1).await?);
    assert!(!enterprise(2).await?);
    assert_eq!(plans_built().await, 2, "each first check builds `Plans`");

    assert!(enterprise(1).await?, "a new context reads the stored value");
    assert_eq!(plans_built().await, 2, "a stored value doesn't build `Plans`");

    Ok(())
}

#[tokio::test]
async fn a_missing_service_fails_the_check_naming_the_feature() {
    let error = app()
        .scope(async || Organization { id: 1 }.features().active(single_sign_on).await)
        .await
        .unwrap_err()
        .to_string();

    assert!(error.contains("injecting `single_sign_on` failed"), "{error}");
}

struct Billing;

#[flag]
fn billing_portal(_organization: &Organization, _billing: Inject<Billing>) -> bool {
    true
}

#[tokio::test]
async fn a_failed_service_keeps_its_status_and_headers_when_a_feature_injects_it() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_services(|services| {
            services.bind(|_| async {
                Err::<Billing, _>(laravel::abort_with(503, "Billing is down.").with_header(header::RETRY_AFTER, "60"))
            });
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.get("/billing", || async {
                    Organization { id: 1 }
                        .features()
                        .active(billing_portal)
                        .await
                        .map(|active| active.to_string())
                });
            });
        })
        .create();

    app.get("/billing")
        .await
        .assert_status(503)
        .assert_header("retry-after", "60");
}

#[tokio::test]
async fn fakes_pin_values_for_every_scope() -> laravel::Result<()> {
    let app = app();
    app.scope(async || {
        feature::fake(new_api, true);
        feature::fake(purchase_button, Some(ButtonColor::TartOrange));
    })
    .await;

    app.get("/api/new-api").header("x-member", "3").await.assert_see("true");
    app.get("/api/new-api").await.assert_see("true");
    assert_eq!(
        app.scope(async || Member { id: 7 }.features().value(purchase_button).await)
            .await?,
        Some(ButtonColor::TartOrange)
    );
    assert_eq!(resolutions(&app).await, 0);

    Ok(())
}

#[tokio::test]
async fn closure_fakes_give_scopes_their_own_values() -> laravel::Result<()> {
    let app = app();
    app.scope(async || {
        feature::fake_using(new_api, |member| member.id == 3);
        feature::fake_using(holiday_banner, |member| member.is_some_and(|member| member.id == 5));
        feature::fake_using(purchase_button, |member| {
            (member.id == 4).then_some(ButtonColor::BlueSapphire)
        });
        feature::fake_using(maintenance_banner, |()| false);
    })
    .await;

    app.get("/api/new-api").header("x-member", "3").await.assert_see("true");
    app.get("/api/new-api")
        .header("x-member", "2")
        .await
        .assert_see("false");
    app.get("/api/new-api").await.assert_see("false");
    let values = app
        .scope(async || {
            Ok::<_, laravel::Error>((
                Member { id: 5 }.features().active(holiday_banner).await?,
                feature::guest::<Member>().active(holiday_banner).await?,
                Member { id: 4 }.features().value(purchase_button).await?,
                Member { id: 2 }.features().value(purchase_button).await?,
                feature::active(maintenance_banner).await?,
            ))
        })
        .await?;

    assert_eq!(values, (true, false, Some(ButtonColor::BlueSapphire), None, false));
    assert_eq!(resolutions(&app).await, 0);

    Ok(())
}

#[test]
fn replacing_a_fake_closure_drops_the_earlier_one_outside_the_lock() {
    struct ReentrantDrop;

    impl Drop for ReentrantDrop {
        fn drop(&mut self) {
            // Re-entering `Fakes` from `Drop` deadlocks if `insert` still holds its lock...
            feature::fake(maintenance_banner, false);
        }
    }

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let app = app();
            app.scope(async || {
                let guard = ReentrantDrop;
                feature::fake_using(new_api, move |member| {
                    let _ = &guard;
                    member.id == 1
                });
                feature::fake(new_api, true);
            })
            .await;
            assert!(
                !app.scope(async || feature::active(maintenance_banner).await)
                    .await
                    .unwrap()
            );
        });
        let _ = done_tx.send(());
    });

    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("replacing a fake closure must not deadlock when dropping the earlier closure");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_first_checks_agree_on_one_stored_value() -> laravel::Result<()> {
    let app = app();

    let checks = (0..8).map(|_| app.scope(async || Member { id: 1 }.features().value(ticket).await));
    let tickets: Vec<_> = futures_util::future::try_join_all(checks).await?;

    let resolved = resolutions(&app).await;
    assert!(resolved > 1, "the checks overlapped");
    assert!(tickets.iter().all(|drawn| *drawn == tickets[0]), "{tickets:?}");
    assert_eq!(
        app.scope(async || Member { id: 1 }.features().value(ticket).await)
            .await?,
        tickets[0]
    );
    assert_eq!(resolutions(&app).await, resolved, "the agreed value is stored");

    Ok(())
}

#[tokio::test]
async fn purge_deletes_stored_values_by_name() -> laravel::Result<()> {
    let app = app();
    let store_all = async || {
        app.scope(async || {
            let member = Member { id: 2 };
            member.features().active(new_api).await?;
            member.features().active(purchase_button).await?;
            feature::active(maintenance_banner).await
        })
        .await
    };
    store_all().await?;
    let resolved = resolutions(&app).await;

    app.command("feature:purge new_api purchase-button")
        .await
        .assert_successful()
        .assert_error_output_contains(
            "Feature store `memory` only reaches this process, so other processes keep their values.",
        )
        .assert_error_output_contains("2 features purged.");
    store_all().await?;
    assert_eq!(resolutions(&app).await, resolved + 2, "both resolve again");

    app.command("feature:purge --except new_api")
        .await
        .assert_successful()
        .assert_error_output_contains("2 features purged.");
    store_all().await?;
    assert_eq!(resolutions(&app).await, resolved + 4);

    app.command("feature:purge --except-defined")
        .await
        .assert_successful()
        .assert_error_output_contains("No features to purge.");

    app.command("feature:purge maintenance_banner")
        .await
        .assert_successful()
        .assert_error_output_contains("Feature `maintenance_banner` purged.");
    app.command("feature:purge new_api new_api")
        .await
        .assert_successful()
        .assert_error_output_contains("Feature `new_api` purged.");
    app.command("feature:purge")
        .await
        .assert_successful()
        .assert_error_output_contains("Feature `purchase-button` purged.");
    app.command("feature:purge")
        .await
        .assert_successful()
        .assert_error_output_contains("No features to purge.");

    let purged = app.command("feature:purge no_such new_api").await;
    purged
        .assert_successful()
        .assert_error_output_contains("Feature `no_such` isn't defined or stored.")
        .assert_error_output_contains("Feature `new_api` purged.");
    app.command("feature:purge purchase_button")
        .await
        .assert_successful()
        .assert_error_output_contains(
            "Feature `purchase_button` isn't defined or stored. Did you mean `purchase-button`?",
        );
    assert!(
        !purged.error_output().contains("`no_such` purged"),
        "{}",
        purged.error_output()
    );

    Ok(())
}

fn flag(name: &str) -> feature::AnyFlag {
    feature::find(name).unwrap_or_else(|| panic!("`{name}` is defined"))
}

#[tokio::test]
async fn flags_found_by_name_change_a_users_value() -> laravel::Result<()> {
    let app = app();
    let new_api_by_name = flag("new_api");

    app.scope(async || Member { id: 3 }.features().activate(&new_api_by_name).await)
        .await?;
    assert!(
        app.scope(async || Member { id: 3 }.features().active(new_api).await)
            .await?
    );
    assert_eq!(
        app.scope(async || Member { id: 3 }.features().value(&new_api_by_name).await)
            .await?,
        json!(true)
    );

    app.scope(async || Member { id: 3 }.features().deactivate(&new_api_by_name).await)
        .await?;
    assert!(
        !app.scope(async || Member { id: 3 }.features().active(&new_api_by_name).await)
            .await?
    );
    assert_eq!(resolutions(&app).await, 0, "writes by name store without resolving");

    Ok(())
}

#[test]
fn find_knows_only_defined_names() {
    assert!(feature::find("retired").is_none());
    assert!(
        feature::find("purchase_button").is_none(),
        "the stored name, not the function's"
    );

    let button = flag("purchase-button");
    assert_eq!(button.name(), "purchase-button");
    assert!(button.is_rich());
    assert!(button.is_for::<Member>());
    assert!(!button.is_for::<Team>());
    assert!(!flag("new_api").is_rich());
    assert!(flag("maintenance_banner").is_for::<laravel::feature::Global>());
}

#[tokio::test]
async fn rich_values_by_name_are_decoded_into_the_flags_type() -> laravel::Result<()> {
    let app = app();
    let button = flag("purchase-button");

    app.scope(async || {
        Member { id: 1 }
            .features()
            .activate_with(&button, json!("tart-orange"))
            .await
    })
    .await?;

    assert_eq!(
        app.scope(async || Member { id: 1 }.features().value(&button).await)
            .await?,
        json!("tart-orange")
    );
    assert_eq!(
        app.scope(async || Member { id: 1 }.features().value(purchase_button).await)
            .await?,
        Some(ButtonColor::TartOrange)
    );
    assert_eq!(
        app.scope(async || Member { id: 7 }.features().value(&button).await)
            .await?,
        json!(false),
        "inactive is `false`"
    );

    Ok(())
}

#[tokio::test]
async fn a_value_that_doesnt_fit_is_a_422_and_stores_nothing() -> laravel::Result<()> {
    let app = app();
    let button = flag("purchase-button");
    app.scope(async || {
        Member { id: 1 }
            .features()
            .activate_with(purchase_button, ButtonColor::BlueSapphire)
            .await
    })
    .await?;

    for value in [json!("magenta"), json!(false), json!({ "color": "blue-sapphire" })] {
        let error = app
            .scope(async || Member { id: 1 }.features().activate_with(&button, value.clone()).await)
            .await
            .unwrap_err();
        assert_eq!(error.status(), 422, "{value}: {error}");
        assert!(error.to_string().contains("`purchase-button` flag"), "{value}: {error}");
    }

    assert_eq!(
        app.scope(async || Member { id: 1 }.features().value(purchase_button).await)
            .await?,
        Some(ButtonColor::BlueSapphire)
    );

    Ok(())
}

#[tokio::test]
async fn flags_of_another_scope_or_kind_are_server_errors() -> laravel::Result<()> {
    let app = app();

    let errors = app
        .scope(async || {
            let features = Member { id: 3 }.features();
            [
                features.activate(flag("billing_v2")).await,
                features.activate(flag("purchase-button")).await,
                feature::activate(flag("new_api")).await,
                feature::activate_with(flag("new_api"), json!(true)).await,
            ]
        })
        .await;

    let expected = [
        "the `billing_v2` flag is checked for `core::feature::Team`, not `core::feature::Member`",
        "the `purchase-button` flag has a rich value, so it activates with `activate_with`",
        "the `new_api` flag is checked for `core::feature::Member`, not `laravel::feature::Global`",
        "the `new_api` flag is checked for `core::feature::Member`, not `laravel::feature::Global`",
    ];
    for (error, expected) in errors.into_iter().zip(expected) {
        let error = error.unwrap_err();
        assert_eq!(error.status(), 500, "{error}");
        assert_eq!(error.to_string(), expected);
    }
    assert_eq!(
        app.scope(async || Member { id: 3 }.features().all().await).await?["new_api"],
        false,
        "nothing was stored"
    );

    Ok(())
}

#[tokio::test]
async fn everyone_and_application_wide_functions_take_flags_by_name() -> laravel::Result<()> {
    let app = app();
    for id in [1, 3] {
        app.scope(async || Member { id }.features().active(new_api).await)
            .await?;
    }

    app.scope(async || feature::everyone().activate(flag("new_api")).await)
        .await?;
    for id in [1, 3] {
        assert!(
            app.scope(async || Member { id }.features().active(new_api).await)
                .await?
        );
    }

    let banner = flag("maintenance_banner");
    app.scope(async || feature::deactivate(&banner).await).await?;
    assert!(!app.scope(async || feature::active(maintenance_banner).await).await?);
    assert_eq!(app.scope(async || feature::value(&banner).await).await?, json!(false));

    Ok(())
}

#[test]
fn defined_lists_flags_by_stored_name() {
    let names: Vec<String> = feature::defined().map(|flag| flag.name().to_owned()).collect();
    assert!(names.is_sorted(), "{names:?}");

    let members: Vec<String> = feature::defined()
        .filter(|flag| flag.is_for::<Member>())
        .map(|flag| flag.name().to_owned())
        .collect();
    assert_eq!(
        members,
        ["holiday_banner", "new_api", "new_checkout", "purchase-button", "ticket"]
    );
}

#[tokio::test]
async fn an_admin_endpoint_changes_a_flag_by_name() -> laravel::Result<()> {
    let app = app();
    let color = async || {
        app.scope(async || Member { id: 1 }.features().value(purchase_button).await)
            .await
    };

    app.put("/api/members/1/flags/purchase-button")
        .json(json!({ "value": "tart-orange" }))
        .await
        .assert_no_content();
    assert_eq!(color().await?, Some(ButtonColor::TartOrange));

    app.put("/api/members/1/flags/purchase-button")
        .json(json!({ "value": "magenta" }))
        .await
        .assert_status(422)
        .assert_see("The value doesn't fit the `purchase-button` flag");
    app.put("/api/members/1/flags/retired")
        .json(json!({ "value": "tart-orange" }))
        .await
        .assert_not_found();
    assert_eq!(color().await?, Some(ButtonColor::TartOrange));

    app.put("/api/members/1/flags/purchase-button")
        .json(json!({ "value": null }))
        .await
        .assert_no_content();
    assert_eq!(color().await?, None);

    // A `bool` flag takes `true`, the only value that fits it.
    let new_api_active = async || {
        app.scope(async || Member { id: 1 }.features().active(new_api).await)
            .await
    };
    assert!(!new_api_active().await?);
    app.put("/api/members/1/flags/new_api")
        .json(json!({ "value": "yes" }))
        .await
        .assert_status(422)
        .assert_see("The value doesn't fit the `new_api` flag");
    assert!(!new_api_active().await?);
    app.put("/api/members/1/flags/new_api")
        .json(json!({ "value": true }))
        .await
        .assert_no_content();
    assert!(new_api_active().await?);
    app.put("/api/members/1/flags/new_api")
        .json(json!({ "value": null }))
        .await
        .assert_no_content();
    assert!(!new_api_active().await?);

    Ok(())
}

/// A store whose values the test reads directly.
#[derive(Clone, Default)]
struct SharedStore(Arc<Mutex<StoredValues>>);

impl SharedStore {
    fn rows(&self) -> std::sync::MutexGuard<'_, StoredValues> {
        self.0.lock().unwrap()
    }

    fn value(&self, feature: &str, member: u64) -> Option<String> {
        self.rows()
            .get(&(feature.to_owned(), ScopeKey::new("members", member)))
            .cloned()
    }
}

impl FeatureStore for SharedStore {
    async fn get_many(&self, features: &[&str], scopes: &[ScopeKey]) -> laravel::Result<StoredValues> {
        let rows = self.rows();
        let mut found = StoredValues::new();
        for feature in features {
            for scope in scopes {
                let key = ((*feature).to_owned(), scope.clone());
                if let Some(value) = rows.get(&key) {
                    found.insert(key, value.clone());
                }
            }
        }
        Ok(found)
    }

    async fn add(&self, feature: &str, scope: &ScopeKey, value: &str) -> laravel::Result<Option<String>> {
        let mut rows = self.rows();
        let key = (feature.to_owned(), scope.clone());
        if let Some(earlier) = rows.get(&key) {
            return Ok(Some(earlier.clone()));
        }
        rows.insert(key, value.to_owned());
        Ok(None)
    }

    async fn set(&self, feature: &str, scope: &ScopeKey, value: &str) -> laravel::Result<()> {
        self.rows()
            .insert((feature.to_owned(), scope.clone()), value.to_owned());
        Ok(())
    }

    async fn update_all(&self, feature: &str, value: &str) -> laravel::Result<()> {
        for ((name, _), stored) in self.rows().iter_mut() {
            if name == feature {
                value.clone_into(stored);
            }
        }
        Ok(())
    }

    async fn forget(&self, feature: &str, scope: &ScopeKey) -> laravel::Result<()> {
        self.rows().remove(&(feature.to_owned(), scope.clone()));
        Ok(())
    }

    async fn purge(&self, features: &[&str]) -> laravel::Result<()> {
        self.rows().retain(|(name, _), _| !features.contains(&name.as_str()));
        Ok(())
    }

    async fn stored_names(&self) -> laravel::Result<Vec<String>> {
        Ok(self.rows().keys().map(|(name, _)| name.clone()).collect())
    }

    /// Like a feature flag service, the store defines each flag it holds a value for.
    async fn defined_for(&self, scope: &ScopeKey) -> laravel::Result<Vec<String>> {
        Ok(self
            .rows()
            .keys()
            .filter(|(_, stored)| stored == scope)
            .map(|(name, _)| name.clone())
            .collect())
    }
}

fn app_with_shared_store(store: &SharedStore, env_name: &str) -> Application {
    let registered = store.clone();
    configure()
        .with_env("FEATURE_STORE", env_name)
        .with_services(move |app| {
            app.features().extend("shared", move |_app| {
                let store = registered.clone();
                async move { Ok(store) }
            });
        })
        .create()
}

#[tokio::test]
async fn custom_store_drivers_receive_the_reads_and_writes() -> laravel::Result<()> {
    let store = SharedStore::default();
    store
        .rows()
        .insert(("new_api".to_owned(), ScopeKey::new("members", 3)), "true".to_owned());
    let app = app_with_shared_store(&store, "Shared");

    app.get("/api/new-api").header("x-member", "2").await.assert_see("true");
    app.get("/api/new-api").header("x-member", "3").await.assert_see("true");
    assert_eq!(resolutions(&app).await, 1, "member 3's value is read from the store");
    assert_eq!(store.value("new_api", 2).as_deref(), Some("true"));

    app.scope(async || Member { id: 2 }.features().deactivate(new_api).await)
        .await?;
    assert_eq!(store.value("new_api", 2).as_deref(), Some("false"));

    app.scope(async || feature::everyone().forget(new_api).await).await?;
    assert!(store.rows().is_empty());

    Ok(())
}

#[tokio::test]
async fn stores_can_define_flags_the_code_doesnt() -> laravel::Result<()> {
    let store = SharedStore::default();
    store.rows().extend([
        (
            ("new-onboarding".to_owned(), ScopeKey::new("members", 3)),
            r#""v2""#.to_owned(),
        ),
        (
            ("dark-mode".to_owned(), laravel::feature::Global.feature_key()),
            "true".to_owned(),
        ),
    ]);
    let app = app_with_shared_store(&store, "shared");

    app.scope(async || {
        let member = Member { id: 3 };
        assert!(feature::find("new-onboarding").is_none(), "the code doesn't define it");
        assert!(Member { id: 2 }.features().find("new-onboarding").await?.is_none());
        let flag = member.features().find("new-onboarding").await?.or_abort(404)?;
        assert!(flag.is_external());
        assert_eq!(member.features().value(&flag).await?, json!("v2"));
        assert_eq!(member.features().all().await?["new-onboarding"], json!("v2"));
        assert_eq!(feature::all().await?["dark-mode"], json!(true));
        assert!(
            member
                .features()
                .find("new_api")
                .await?
                .is_some_and(|flag| !flag.is_external())
        );

        member.features().activate_with(&flag, json!("v3")).await?;
        assert_eq!(member.features().value(&flag).await?, json!("v3"));
        member.features().deactivate(&flag).await?;
        assert!(!member.features().active(&flag).await?);
        Ok::<_, laravel::Error>(())
    })
    .await?;
    assert_eq!(store.value("new-onboarding", 3).as_deref(), Some("false"));

    Ok(())
}

#[tokio::test]
async fn unregistered_feature_stores_stop_startup() {
    let error = configure().with_env("FEATURE_STORE", "redis").try_create().unwrap_err();

    assert_eq!(
        error.to_string(),
        "the application's feature store is invalid: the feature store `redis` isn't registered"
    );
}

#[tokio::test]
async fn option_scopes_check_user_or_guest_features_directly() -> laravel::Result<()> {
    use laravel::prelude::*;

    let app = app();

    let (guest_banner, member_banner, guest_all, borrowed_guest) = app
        .scope(async || {
            let nobody: Option<Member> = None;
            let member: Option<Member> = Some(Member { id: 2 });
            let borrowed: Option<&Member> = None;

            Ok::<_, laravel::Error>((
                nobody.features().active(holiday_banner).await?,
                member.features().active(holiday_banner).await?,
                nobody.features().all().await?,
                borrowed.features().active(holiday_banner).await?,
            ))
        })
        .await?;

    assert!(guest_banner);
    assert!(!member_banner);
    assert!(borrowed_guest);
    assert_eq!(guest_all["holiday_banner"], json!(true));
    assert_eq!(guest_all["new_api"], json!(false));

    Ok(())
}
