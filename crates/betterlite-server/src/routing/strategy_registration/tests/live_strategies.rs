use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_router::adaptive_classification::request_type::RequestType;
use betterlite_router::adaptive_selection::default_preferences;
use betterlite_router::adaptive_selection::snapshot::snapshot_cells;
use betterlite_router::adaptive_selection::{SnapshotCell, StateSnapshot};
use betterlite_router::bandit_math::{BanditCell, initial_cell};
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::strategy_registration::error::RegistrationError;
use betterlite_router::strategy_registration::registry::AdaptiveEntry;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::{JoinSet, yield_now};
use tokio::time::{sleep, timeout};
use tokio_postgres::NoTls;

use super::config;
use crate::routes::tests::state_for;
use crate::routing::strategy_registration::catalog::{Admission, release};
use crate::routing::strategy_registration::{LiveStrategies, start};
use crate::server::ServerError;
use crate::state::ServerState;

const MODELS: &str = "
  - model_name: small
    litellm_params:
      model: openai/gpt-4o-mini
  - model_name: middle
    litellm_params:
      model: openai/gpt-4o
";
const BANDIT: &str = "
  - model_name: bandit
    litellm_params:
      model: auto_router/adaptive_router
      adaptive_router_config:
        available_models: [small, middle]
";
const TIERED: &str = "
  - model_name: tiered
    litellm_params:
      model: auto_router/complexity_router
      complexity_router_config:
        tiers: {SIMPLE: small, MEDIUM: middle}
        adaptive: true
        deployment_affinity: false
";
const QUALITY: &str = "
  - model_name: judged
    litellm_params:
      model: auto_router/quality_router
      quality_router_config:
        available_models: []
        default_model: small
";
const INSERT_STATE_SQL: &str = r#"INSERT INTO "LiteLLM_AdaptiveRouterState"
    (router_name, request_type, model_name, alpha, beta, total_samples) VALUES ($1, 'general', 'small', $2, $3, 0)"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Database {
    fixture: PostgresFixture,
    pool: Pool,
}

impl Database {
    async fn start() -> Self {
        let url = Environment::parse_from(["live-strategies-tests"])
            .url
            .map(SecretString::from);
        let statements = catalog_statements(&PACKAGED_CATALOGS).expect("the catalogs are UTF-8");
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .expect("the database fixture");
        let config = fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the fixture URL parses");
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(2)
            .build()
            .expect("the fixture pool builds");
        Self { fixture, pool }
    }

    // a delta another pod flushed for the router's (general, small) cell
    async fn seed(&self, router_name: &str, alpha: f64, beta: f64) {
        let client = self.pool.get().await.expect("a fixture connection");
        client
            .execute(INSERT_STATE_SQL, &[&router_name, &alpha, &beta])
            .await
            .expect("the state row inserts");
    }

    // the proxy's own pool reads general_settings.database_url, without TLS like the fixture
    fn settings(&self) -> String {
        let raw = self.fixture.options.url.expose_secret();
        let separator = if raw.contains('?') { '&' } else { '?' };
        format!("general_settings:\n  database_url: '{raw}{separator}sslmode=disable'\n")
    }

    async fn close(self) {
        self.pool.close();
        self.fixture
            .close_async()
            .await
            .expect("the fixture closes");
    }
}

fn live(state: &ServerState) -> &LiveStrategies {
    state
        .shared
        .strategies
        .get()
        .expect("start sets the strategy slot")
}

fn snapshots(state: &ServerState) -> Vec<Vec<StateSnapshot>> {
    live(state)
        .registration
        .published
        .load()
        .adaptive_snapshots()
}

fn general_small(snapshot: &StateSnapshot) -> &SnapshotCell {
    snapshot
        .cells
        .iter()
        .find(|cell| cell.request_type == RequestType::General && cell.model == "small")
        .expect("the general small cell")
}

async fn started(yaml: &str) -> Arc<ServerState> {
    let state = state_for(&config(yaml));
    start(&state).await.expect("start registers the strategies");
    state
}

#[tokio::test]
async fn live_start_registers_the_configured_adaptive_router() {
    let state = started(&format!("model_list:{BANDIT}{MODELS}")).await;
    let all = snapshots(&state);
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].len(), 1);
    assert_eq!(all[0][0].router_name, "bandit");
    assert_eq!(all[0][0].available_models, ["small", "middle"]);
}

#[tokio::test]
async fn live_start_without_adaptive_routers_sets_an_empty_list() {
    let state = started(&format!("model_list:{MODELS}")).await;
    assert!(snapshots(&state).is_empty());
}

#[tokio::test]
async fn live_a_doubled_quality_router_fails_start() {
    let state = state_for(&config(&format!("model_list:{QUALITY}{QUALITY}{MODELS}")));
    let Err(ServerError::StrategyRegistration(error)) = start(&state).await else {
        panic!("the doubled quality router started");
    };
    let RegistrationError::Duplicate {
        label, model_name, ..
    } = *error
    else {
        panic!("the registration failed for another reason");
    };
    assert_eq!((label, model_name.as_str()), ("Quality-router", "judged"));
    assert!(state.shared.strategies.get().is_none());
}

#[tokio::test]
async fn live_start_loads_the_persisted_state_into_the_adaptive_router() {
    let database = Database::start().await;
    database.seed("bandit", 9.0_f64, 3.0_f64).await;
    let yaml = format!("{}model_list:{BANDIT}{MODELS}", database.settings());
    let state = started(&yaml).await;
    let prior = initial_cell(&default_preferences(), RequestType::General).unwrap();
    let initial = snapshots(&state);
    let loaded = general_small(&initial[0][0]);
    assert_eq!(loaded.alpha.to_bits(), (prior.alpha + 9.0_f64).to_bits());
    assert_eq!(loaded.beta.to_bits(), (prior.beta + 3.0_f64).to_bits());
    // the router learns past the loaded state, and a second load keeps what it learned
    let posterior = BanditCell::new(loaded.alpha + 1.0_f64, loaded.beta).unwrap();
    let learned = snapshot_cells([(loaded.request_type, loaded.model.as_str(), &posterior)]);
    assert_eq!(learned[0].samples, 13);
    let published = live(&state).registration.published.load_full();
    published.adaptive.entries["bandit"][0]
        .strategy
        .adopt_cells(&learned);
    assert_eq!(general_small(&snapshots(&state)[0][0]), &learned[0]);
    live(&state).load_persisted().await.unwrap();
    assert_eq!(general_small(&snapshots(&state)[0][0]), &learned[0]);
    drop(published);
    drop(state);
    database.close().await;
}

#[tokio::test]
async fn live_start_loads_the_persisted_state_into_the_complexity_placement() {
    let database = Database::start().await;
    database.seed("tiered", 4.0_f64, 2.0_f64).await;
    let yaml = format!("{}model_list:{TIERED}{MODELS}", database.settings());
    let state = started(&yaml).await;
    let prior = initial_cell(&default_preferences(), RequestType::General).unwrap();
    let all = snapshots(&state);
    assert_eq!(all[0][0].router_name, "tiered");
    let loaded = general_small(&all[0][0]);
    assert_eq!(loaded.alpha.to_bits(), (prior.alpha + 4.0_f64).to_bits());
    assert_eq!(loaded.beta.to_bits(), (prior.beta + 2.0_f64).to_bits());
    let published = live(&state).registration.published.load_full();
    let AdaptiveEntry::Complexity(strategy) = &*published.adaptive.entries["tiered"][0].strategy
    else {
        panic!("the complexity router's adaptive entry is not its own");
    };
    let placement = strategy.adaptive.as_ref().unwrap();
    placement
        .lock()
        .unwrap()
        .observe(RequestType::General, "small", 1.0_f64, 0.0_f64)
        .unwrap();
    let observed = general_small(&snapshots(&state)[0][0]).clone();
    live(&state).load_persisted().await.unwrap();
    assert_eq!(general_small(&snapshots(&state)[0][0]), &observed);
    assert_eq!(
        observed.alpha.to_bits(),
        (prior.alpha + 4.0_f64 + 1.0_f64).to_bits()
    );
    drop(published);
    drop(state);
    database.close().await;
}

fn bandit(name: &str, models: &[&str]) -> DeploymentSpec {
    let params = format!(
        r#"{{"model":"auto_router/adaptive_router","adaptive_router_config":{{"available_models":{}}}}}"#,
        serde_json::to_string(models).unwrap()
    );
    let info = serde_json::from_str(r#"{"id":"db","db_model":true}"#).unwrap();
    DeploymentSpec::new(
        name.to_owned(),
        serde_json::from_str(&params).unwrap(),
        info,
        JsonObject::new(),
        String::new,
    )
    .unwrap()
}

async fn drained(live: &LiveStrategies) {
    live.tasks.close();
    timeout(Duration::from_secs(8), live.tasks.wait())
        .await
        .unwrap();
}

#[tokio::test]
async fn late_and_replaced_routers_load() {
    let database = Database::start().await;
    database.seed("bandit", 9.0_f64, 3.0_f64).await;
    let state = started(&database.settings()).await;
    let slot = state.shared.strategies.get().unwrap();
    let mut catalog = DeploymentCatalog::default();
    catalog.push(bandit("bandit", &["small"]));
    Admission::default().finalize(slot, &catalog).unwrap();
    drained(slot).await;
    let prior = initial_cell(&default_preferences(), RequestType::General).unwrap();
    let initial = snapshots(&state);
    let loaded = general_small(&initial[0][0]);
    assert_eq!(loaded.alpha.to_bits(), (prior.alpha + 9.0_f64).to_bits());
    assert_eq!(loaded.beta.to_bits(), (prior.beta + 3.0_f64).to_bits());
    release(slot, &catalog.models[0]);
    assert!(snapshots(&state).is_empty());
    let client = database.pool.get().await.unwrap();
    client.batch_execute(r#"UPDATE "LiteLLM_AdaptiveRouterState" SET alpha=17;
        INSERT INTO "LiteLLM_AdaptiveRouterState"
        (router_name,request_type,model_name,alpha,beta,total_samples) VALUES ('bandit','general','middle',5,4,0)"#)
        .await.unwrap();
    drop(client);
    catalog.models[0] = bandit("bandit", &["small", "middle"]);
    Admission::default().finalize(slot, &catalog).unwrap();
    drained(slot).await;
    let replaced = snapshots(&state);
    let current = &replaced[0][0];
    assert_eq!(
        general_small(current).alpha.to_bits(),
        (prior.alpha + 17.0_f64).to_bits()
    );
    let middle = current
        .cells
        .iter()
        .find(|cell| cell.request_type == RequestType::General && cell.model == "middle")
        .unwrap();
    assert_eq!(middle.beta.to_bits(), (prior.beta + 4.0_f64).to_bits());
    drop(state);
    database.close().await;
}

async fn removed_once(state: &ServerState, name: &str) {
    let slot = state.shared.strategies.get().unwrap();
    let mut catalog = DeploymentCatalog::default();
    catalog.push(bandit(name, &["small"]));
    Admission::default().finalize(slot, &catalog).unwrap();
    drained(slot).await;
    Admission::default().finalize(slot, &catalog).unwrap();
    assert_eq!(slot.tasks.len(), 0);
    let service = {
        let entries = slot.persistence.entries.lock().unwrap();
        assert_eq!(entries.len(), 1);
        Arc::clone(entries.values().next().unwrap().service.as_ref().unwrap())
    };
    service
        .add_state_delta(RequestType::General, "small", 2.0_f64, 1.0_f64)
        .await
        .unwrap();
    let weak = Arc::downgrade(&service);
    drop(service);
    release(slot, &catalog.models[0]);
    drained(slot).await;
    assert!(slot.persistence.entries.lock().unwrap().is_empty());
    assert!(weak.upgrade().is_none());
}

#[tokio::test]
async fn released_services_drain() {
    let database = Database::start().await;
    let state = started(&database.settings()).await;
    removed_once(&state, "one").await;
    removed_once(&state, "two").await;
    removed_once(&state, "three").await;
    let client = database.pool.get().await.unwrap();
    let rows = client
        .query(
            r#"SELECT router_name FROM "LiteLLM_AdaptiveRouterState" WHERE alpha=2 AND beta=1"#,
            &[],
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 3);
    drop(client);
    drop(state);
    database.close().await;
}

async fn wait_for_reader(pool: &Pool) {
    let client = pool.get().await.unwrap();
    let waiting = async {
        loop {
            let rows = client.query(r#"SELECT 1 FROM pg_locks WHERE NOT granted AND database = (SELECT oid FROM pg_database WHERE datname=current_database()) AND relation='"LiteLLM_AdaptiveRouterState"'::regclass"#, &[]).await.unwrap();
            if !rows.is_empty() {
                return;
            }
            yield_now().await;
        }
    };
    timeout(Duration::from_secs(4), waiting).await.unwrap();
}

fn database_router(database: &Database) -> Arc<ServerState> {
    let state = state_for(&config(&database.settings()));
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    parts.entries = serde_json::from_str(r#"[{"model_name":"old","model_info":{"db_model":true,"id":"db"},
        "litellm_params":{"model":"auto_router/adaptive_router","adaptive_router_config":{"available_models":["small"]}}}]"#).unwrap();
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    state
}

#[tokio::test]
async fn edit_during_startup_load() {
    let database = Database::start().await;
    database.seed("late", 7.0_f64, 3.0_f64).await;
    let state = database_router(&database);
    let mut client = database.pool.get().await.unwrap();
    let transaction = client.transaction().await.unwrap();
    transaction
        .batch_execute(r#"LOCK TABLE "LiteLLM_AdaptiveRouterState" IN ACCESS EXCLUSIVE MODE"#)
        .await
        .unwrap();
    let starting = Arc::clone(&state);
    let mut jobs = JoinSet::new();
    jobs.spawn(async move { start(&starting).await });
    wait_for_reader(&database.pool).await;
    let reconciliation = state.shared.model_reconcile_lock.try_lock().unwrap();
    let slot = state.shared.strategies.get().unwrap();
    let router = state.shared.router.get().unwrap();
    let original = router.catalog_snapshot();
    release(slot, &original.models[0]);
    let mut changed = DeploymentCatalog::default();
    changed.push(bandit("late", &["small"]));
    Admission::default().finalize(slot, &changed).unwrap();
    *router.catalog.write().unwrap() = Arc::new(changed);
    drop(reconciliation);
    transaction.commit().await.unwrap();
    jobs.join_next().await.unwrap().unwrap().unwrap();
    drained(slot).await;
    let all = snapshots(&state);
    assert_eq!(all.len(), 1);
    assert_eq!(all[0][0].router_name, "late");
    let prior = initial_cell(&default_preferences(), RequestType::General).unwrap();
    assert_eq!(
        general_small(&all[0][0]).alpha.to_bits(),
        (prior.alpha + 7.0_f64).to_bits()
    );
    assert_eq!(slot.persistence.entries.lock().unwrap().len(), 1);
    drop(client);
    drop(state);
    database.close().await;
}

fn register_late_placement(state: &ServerState) -> Arc<AdaptiveEntry> {
    let spec = DeploymentSpec::new(
        "late".to_owned(),
        serde_json::from_str(r#"{"model":"auto_router/complexity_router","complexity_router_config":
            {"tiers":{"SIMPLE":"small","MEDIUM":"middle"},"adaptive":true,"deployment_affinity":false}}"#)
            .unwrap(),
        serde_json::from_str(r#"{"id":"db","db_model":true}"#).unwrap(),
        JsonObject::new(),
        String::new,
    )
    .unwrap();
    let slot = state.shared.strategies.get().unwrap();
    let admission = Admission::default();
    let mut catalog = DeploymentCatalog::default();
    admission.admit(slot, &catalog, &spec).unwrap();
    catalog.push(spec);
    admission.finalize(slot, &catalog).unwrap();
    let published = slot.registration.published.load_full();
    Arc::clone(&published.adaptive.entries["late"][0].strategy)
}

fn observe_late_placement(entry: &AdaptiveEntry) -> StateSnapshot {
    let AdaptiveEntry::Complexity(strategy) = entry else {
        panic!("expected an adaptive placement");
    };
    let mut placement = strategy.adaptive.as_ref().unwrap().lock().unwrap();
    for model in ["small", "middle"] {
        placement
            .observe(RequestType::General, model, 1.0_f64, 0.0_f64)
            .unwrap();
    }
    drop(placement);
    entry.snapshot().unwrap()
}

#[rstest]
#[case::partial(Some(7.0_f64), Some(12.0_f64))]
#[case::empty(None, None)]
#[case::zero_delta(Some(0.0_f64), Some(5.0_f64))]
#[tokio::test]
async fn late_partial_load_keeps_unmatched_observations(
    #[case] persisted: Option<f64>,
    #[case] expected_alpha: Option<f64>,
) {
    let database = Database::start().await;
    if let Some(alpha) = persisted {
        database.seed("late", alpha, 0.0_f64).await;
    }
    let state = started(&database.settings()).await;
    let mut client = database.pool.get().await.unwrap();
    let transaction = client.transaction().await.unwrap();
    transaction
        .batch_execute(r#"LOCK TABLE "LiteLLM_AdaptiveRouterState" IN ACCESS EXCLUSIVE MODE"#)
        .await
        .unwrap();
    let entry = register_late_placement(&state);
    wait_for_reader(&database.pool).await;
    let before = observe_late_placement(&entry);
    transaction.commit().await.unwrap();
    drained(live(&state)).await;
    assert_partial_merge(&before, &entry.snapshot().unwrap(), expected_alpha);
    drop(entry);
    drop(client);
    drop(state);
    database.close().await;
}

fn assert_partial_merge(
    before: &StateSnapshot,
    after: &StateSnapshot,
    expected_alpha: Option<f64>,
) {
    let Some(alpha) = expected_alpha else {
        assert_eq!(after.cells, before.cells);
        return;
    };
    let unmatched =
        |cell: &&SnapshotCell| cell.request_type != RequestType::General || cell.model != "small";
    assert!(
        after
            .cells
            .iter()
            .filter(unmatched)
            .eq(before.cells.iter().filter(unmatched))
    );
    let prior = initial_cell(&default_preferences(), RequestType::General).unwrap();
    assert_eq!(general_small(after).alpha.to_bits(), alpha.to_bits());
    assert_eq!(general_small(after).beta.to_bits(), prior.beta.to_bits());
}

#[tokio::test]
async fn late_failed_load_keeps_observations() {
    let database = Database::start().await;
    let state = started(&database.settings()).await;
    let client = database.pool.get().await.unwrap();
    client
        .batch_execute(
            r#"ALTER TABLE "LiteLLM_AdaptiveRouterState" RENAME TO "UnavailableAdaptiveState""#,
        )
        .await
        .unwrap();
    let entry = register_late_placement(&state);
    let before = observe_late_placement(&entry);
    drained(live(&state)).await;
    assert_eq!(entry.snapshot().unwrap().cells, before.cells);
    drop(entry);
    drop(client);
    drop(state);
    database.close().await;
}

#[tokio::test]
async fn stalled_load_is_bounded() {
    let database = Database::start().await;
    let state = started(&database.settings()).await;
    let mut client = database.pool.get().await.unwrap();
    let transaction = client.transaction().await.unwrap();
    transaction
        .batch_execute(r#"LOCK TABLE "LiteLLM_AdaptiveRouterState" IN ACCESS EXCLUSIVE MODE"#)
        .await
        .unwrap();
    let slot = state.shared.strategies.get().unwrap();
    let mut catalog = DeploymentCatalog::default();
    catalog.push(bandit("old", &["small"]));
    Admission::default().finalize(slot, &catalog).unwrap();
    wait_for_reader(&database.pool).await;
    timeout(Duration::from_secs(1), slot.load_persisted())
        .await
        .unwrap()
        .unwrap();
    release(slot, &catalog.models[0]);
    catalog.models[0] = bandit("temporary", &["small"]);
    Admission::default().finalize(slot, &catalog).unwrap();
    Admission::default().finalize(slot, &catalog).unwrap();
    release(slot, &catalog.models[0]);
    assert_eq!(slot.tasks.len(), 1);
    drained(slot).await;
    assert!(slot.persistence.entries.lock().unwrap().is_empty());
    transaction.rollback().await.unwrap();
    drop(client);
    drop(state);
    database.close().await;
}

#[tokio::test]
async fn timeout_keeps_flusher() {
    let database = Database::start().await;
    let state = started(&database.settings()).await;
    let mut client = database.pool.get().await.unwrap();
    let transaction = client.transaction().await.unwrap();
    transaction
        .batch_execute(r#"LOCK TABLE "LiteLLM_AdaptiveRouterState" IN ACCESS EXCLUSIVE MODE"#)
        .await
        .unwrap();
    let slot = state.shared.strategies.get().unwrap();
    let mut catalog = DeploymentCatalog::default();
    catalog.push(bandit("late", &["small"]));
    Admission::default().finalize(slot, &catalog).unwrap();
    wait_for_reader(&database.pool).await;
    drained(slot).await;
    transaction.rollback().await.unwrap();
    let service = {
        let entries = slot.persistence.entries.lock().unwrap();
        Arc::clone(entries.values().next().unwrap().service.as_ref().unwrap())
    };
    service
        .add_state_delta(RequestType::General, "small", 2.0_f64, 1.0_f64)
        .await
        .unwrap();
    let flushed = async {
        let query = r#"SELECT 1 FROM "LiteLLM_AdaptiveRouterState" WHERE router_name='late' AND alpha=2 AND beta=1"#;
        while client.query_opt(query, &[]).await.unwrap().is_none() {
            sleep(Duration::from_millis(100)).await;
        }
    };
    timeout(Duration::from_secs(15), flushed).await.unwrap();
    assert_eq!(snapshots(&state)[0][0].router_name, "late");
    release(slot, &catalog.models[0]);
    drained(slot).await;
    drop(service);
    drop(client);
    drop(state);
    database.close().await;
}

fn tagged_catalog() -> DeploymentCatalog {
    let mut catalog = DeploymentCatalog::default();
    catalog.push(bandit("shared", &["small"]));
    let mut sibling = bandit("shared", &["middle"]);
    sibling.litellm_params.insert(
        "tags".to_owned(),
        serde_json::from_str(r#"["green"]"#).unwrap(),
    );
    sibling
        .model_info
        .insert("id".to_owned(), Json::Text("other".to_owned()));
    catalog.push(sibling);
    catalog
}

#[tokio::test]
async fn tagged_service_survives() {
    let database = Database::start().await;
    let state = started(&database.settings()).await;
    let slot = state.shared.strategies.get().unwrap();
    let catalog = tagged_catalog();
    Admission::default().finalize(slot, &catalog).unwrap();
    drained(slot).await;
    let surviving = {
        let entries = slot.persistence.entries.lock().unwrap();
        assert_eq!(entries.len(), 2);
        let service = entries
            .last_key_value()
            .unwrap()
            .1
            .service
            .as_ref()
            .unwrap();
        let other = entries
            .first_key_value()
            .unwrap()
            .1
            .service
            .as_ref()
            .unwrap();
        assert!(!Arc::ptr_eq(service, other));
        Arc::downgrade(service)
    };
    release(slot, &catalog.models[0]);
    drained(slot).await;
    assert_eq!(slot.persistence.entries.lock().unwrap().len(), 1);
    assert!(surviving.upgrade().is_some());
    release(slot, &catalog.models[1]);
    drained(slot).await;
    assert!(surviving.upgrade().is_none());
    drop(state);
    database.close().await;
}
