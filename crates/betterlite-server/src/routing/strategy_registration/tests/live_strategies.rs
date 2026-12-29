use std::sync::Arc;
use std::time::Duration;

use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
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
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::time::timeout;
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

#[tokio::test]
async fn late_and_replaced_routers_load() {
    let database = Database::start().await;
    database.seed("bandit", 9.0_f64, 3.0_f64).await;
    let state = started(&database.settings()).await;
    let slot = state.shared.strategies.get().unwrap();
    let params = serde_json::from_str(
        r#"{"model":"auto_router/adaptive_router","adaptive_router_config":{"available_models":["small"]}}"#,
    )
    .unwrap();
    let info = serde_json::from_str(r#"{"id":"db","db_model":true}"#).unwrap();
    let spec = DeploymentSpec::new(
        "bandit".to_owned(),
        params,
        info,
        JsonObject::new(),
        String::new,
    )
    .unwrap();
    let mut catalog = DeploymentCatalog::default();
    catalog.push(spec);
    Admission::default().finalize(slot, &catalog).unwrap();
    let tasks = &slot.tasks;
    tasks.close();
    timeout(Duration::from_secs(5), tasks.wait()).await.unwrap();
    let prior = initial_cell(&default_preferences(), RequestType::General).unwrap();
    let initial = snapshots(&state);
    let loaded = general_small(&initial[0][0]);
    assert_eq!(loaded.alpha.to_bits(), (prior.alpha + 9.0_f64).to_bits());
    assert_eq!(loaded.beta.to_bits(), (prior.beta + 3.0_f64).to_bits());
    release(slot, &catalog.models[0]);
    assert!(snapshots(&state).is_empty());
    Admission::default().finalize(slot, &catalog).unwrap();
    timeout(Duration::from_secs(5), tasks.wait()).await.unwrap();
    assert_eq!(general_small(&snapshots(&state)[0][0]), loaded);
    drop(state);
    database.close().await;
}
