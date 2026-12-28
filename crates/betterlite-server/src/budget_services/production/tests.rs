#![cfg(test)]

use std::error::Error as _;
use std::sync::Arc;

use betterlite_auth::auth_cache::{AuthCache, gateway_cache};
use betterlite_auth::budget_primitives::window_start::DurationParser;
use betterlite_auth::model_budget_values::candidates::{
    BedrockCatalog as _, budget_model_candidates,
};
use betterlite_auth::reservation_settlement::error::SettlementError;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::spend_writes::error::{LayersError, SpendWriteError};
use betterlite_cache::backend::BackendError;
use betterlite_cache::backend::memory::MemoryCacheOps as _;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::source::CatalogStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::READ_SPEND_TABLES;
use betterlite_server_management::key_info::spend::{
    DatabaseSpend, KeySpend as _, OwnedDurations, WindowSpendRequest,
};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;
use tokio_util::task::TaskTracker;

use super::super::error::BudgetServicesError;
use super::{CatalogBedrock, ProductionBudget, build, counter_cache};
use crate::routes::tests::snapshot_over;
use crate::routing::routing_value_store::wall_clock;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn auth_cache() -> Arc<AuthCache<DualCache<LocalMemoryOps>>> {
    let ordinary = LocalMemoryOps::new(1024_i64, Arc::new(|| 0.0_f64)).unwrap();
    let key_objects = LocalMemoryOps::new(1024_i64, Arc::new(|| 0.0_f64)).unwrap();
    let settings = DualCacheSettings {
        default_in_memory_ttl: Some(60.0_f64),
        default_redis_ttl: None,
        batch_cache_expiry: None,
        max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
        redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
    };
    Arc::new(gateway_cache(
        Arc::new(ordinary),
        Arc::new(key_objects),
        None,
        settings,
        45.0_f64,
    ))
}

fn production_budget(
    db: Option<Arc<PostgresStore>>,
    reservations_enabled: bool,
) -> ProductionBudget {
    ProductionBudget {
        db,
        auth_cache: auth_cache(),
        model_cost: Arc::new(CatalogStore::bundled()),
        tasks: TaskTracker::new(),
        reservations_enabled,
        spend_counter_cache: counter_cache(wall_clock()).unwrap(),
    }
}

async fn database() -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["budget-production-tests"])
        .url
        .map(SecretString::from);
    let statements = vec![
        READ_SPEND_TABLES.to_owned(),
        r#"CREATE TABLE "LiteLLM_VerificationToken" (token text PRIMARY KEY, spend double precision);
INSERT INTO "LiteLLM_VerificationToken" (token, spend) VALUES ('token-1', 8.0);"#
            .to_owned(),
    ];
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
    let pool = Pool::builder(manager).max_size(1).build().unwrap();
    (fixture, pool)
}

#[test]
fn production_budget_keeps_the_given_counter_cache() {
    let given = counter_cache(wall_clock()).unwrap();
    let mut inputs = production_budget(None, false);
    inputs.spend_counter_cache = Arc::clone(&given);
    let budget = build(inputs).unwrap();
    assert!(Arc::ptr_eq(&budget.spend_counter_cache, &given));
}

#[test]
fn production_budget_counter_cache_is_memory_only_with_lite_llm_ttl() {
    let budget = build(production_budget(None, false)).unwrap();
    let cache = &budget.spend_counter_cache;
    assert!(cache.redis_cache.read().unwrap().is_none());
    assert_eq!(*cache.default_in_memory_ttl.read().unwrap(), Some(60.0_f64));
    assert!(cache.default_redis_ttl.read().unwrap().is_none());
}

#[tokio::test]
async fn production_budget_without_database_and_reservations_disabled_builds() {
    let budget = build(production_budget(None, false)).unwrap();
    let counters = budget
        .services
        .spend_counters()
        .expect("the spend counters");
    let key = "spend:key:token-1";
    let refused = counters
        .writer
        .add_spend(key, Decimal::ONE)
        .await
        .unwrap_err();
    assert!(matches!(
        refused,
        SpendWriteError::Layers(LayersError::Unavailable)
    ));
    let _counted = budget
        .spend_counter_cache
        .in_memory_cache
        .increment_cache(key, 2.0_f64, None)
        .unwrap();
    let spend = counters
        .reader
        .read_spend(key, Decimal::ZERO, Decimal::MAX)
        .await
        .unwrap();
    assert_eq!(spend, Decimal::from(2_i32));
}

#[tokio::test]
async fn production_budget_without_database_and_reservations_enabled_builds() {
    let budget = build(production_budget(None, true)).unwrap();
    let counters = budget
        .services
        .spend_counters()
        .expect("the spend counters");
    let key = "spend:key:token-1";
    let refused = counters
        .writer
        .add_spend(key, Decimal::ONE)
        .await
        .unwrap_err();
    assert!(matches!(
        refused,
        SpendWriteError::Layers(LayersError::Unavailable)
    ));
    let handle = ReservationHandle::new(Decimal::ONE, Vec::new(), Decimal::ZERO);
    let settled = budget
        .services
        .settlement()
        .release(&handle)
        .await
        .unwrap_err();
    assert!(matches!(
        settled,
        SettlementError::Write(SpendWriteError::Layers(LayersError::Unavailable))
    ));
    let _counted = budget
        .spend_counter_cache
        .in_memory_cache
        .increment_cache(key, 2.0_f64, None)
        .unwrap();
    let spend = counters
        .reader
        .read_spend(key, Decimal::ZERO, Decimal::MAX)
        .await
        .unwrap();
    assert_eq!(spend, Decimal::from(2_i32));
}

#[test]
fn production_budget_cache_error_preserves_backend_source() {
    let error = BudgetServicesError::Cache(BackendError::Unsupported("memory cache"));
    assert_eq!(error.to_string(), "the spend cache could not be built");
    let preserved = error.source().expect("the backend error source");
    assert_eq!(
        preserved.to_string(),
        "the memory cache operation is not implemented by this cache backend"
    );
}

#[tokio::test]
async fn production_budget_with_database_builds_settlement() {
    let (fixture, pool) = database().await;
    let store = Arc::new(PostgresStore {
        pool: Some(pool.clone()),
    });
    let budget = build(production_budget(Some(store), true)).unwrap();
    let counters = budget
        .services
        .spend_counters()
        .expect("the spend counters");
    let key = "spend:key:token-1";
    counters
        .writer
        .add_spend(key, Decimal::from(3_i32))
        .await
        .unwrap();
    let cached = counters
        .reader
        .read_spend(key, Decimal::ZERO, Decimal::from(10_i32))
        .await
        .unwrap();
    assert_eq!(cached, Decimal::from(3_i32));
    // the floor read reaches the database row through the production reseed, above the counter and fallback
    let floor = counters
        .reader
        .read_spend(key, Decimal::from(5_i32), Decimal::from(10_i32))
        .await
        .unwrap();
    assert_eq!(floor, Decimal::from(8_i32));
    drop(counters);
    drop(budget);
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn production_budget_window_spend_returns_fallback_without_database() {
    let parser: Arc<dyn DurationParser + Send + Sync> = Arc::new(OwnedDurations {
        zones: TimeZoneDatabase::from_env(),
    });
    let spend =
        DatabaseSpend::new(PostgresStore { pool: None }, parser, TaskTracker::new()).unwrap();
    let amount = spend
        .window_spend(WindowSpendRequest {
            counter_key: "spend:user:u1".to_owned(),
            fallback_spend: Decimal::from(4_i32),
            max_budget: None,
            entity_id: "u1",
            duration: "1d",
            start: None,
        })
        .await
        .unwrap();
    assert_eq!(amount, Decimal::from(4_i32));
}

#[test]
fn production_budget_catalog_bedrock_prices_bedrock_entry_and_splits_vendor() {
    let catalog = CatalogBedrock {
        model_cost: Arc::new(CatalogStore::bundled()),
    };
    let model = "us.anthropic.claude-opus-4-8";
    let base = catalog.base_model(model);
    assert_eq!(base, "anthropic.claude-opus-4-8");
    assert!(catalog.prices_as_bedrock(&base));
    assert_eq!(
        budget_model_candidates(model, &catalog),
        vec![
            model.to_owned(),
            "anthropic.claude-opus-4-8".to_owned(),
            "claude-opus-4-8".to_owned(),
        ]
    );
}

#[test]
fn production_budget_catalog_bedrock_rejects_non_bedrock_catalog_entries() {
    let catalog = CatalogBedrock {
        model_cost: Arc::new(CatalogStore::bundled()),
    };
    assert_eq!(catalog.base_model("azure/gpt-4.1"), "azure/gpt-4.1");
    assert!(!catalog.prices_as_bedrock("azure/gpt-4.1"));
    assert_eq!(
        budget_model_candidates("azure/gpt-4.1", &catalog),
        vec!["azure/gpt-4.1".to_owned(), "gpt-4.1".to_owned()]
    );
    assert_eq!(catalog.base_model("gpt-image-1.5"), "gpt-image-1.5");
    assert!(!catalog.prices_as_bedrock("gpt-image-1.5"));
    assert_eq!(
        budget_model_candidates("gpt-image-1.5", &catalog),
        vec!["gpt-image-1.5".to_owned()]
    );
    assert!(!catalog.prices_as_bedrock("missing-model"));
}

#[test]
fn production_budget_follows_a_swapped_cost_map() {
    let catalog = CatalogBedrock {
        model_cost: Arc::new(CatalogStore::bundled()),
    };
    let model = "us.swapped-vendor.budget-model";
    let base = catalog.base_model(model);
    assert!(!catalog.prices_as_bedrock(&base));
    catalog.model_cost.store(snapshot_over(&format!(
        r#"{{"{base}": {{"litellm_provider": "bedrock"}}}}"#
    )));
    assert!(catalog.prices_as_bedrock(&base));
    assert_eq!(
        budget_model_candidates(model, &catalog),
        vec![model.to_owned(), base, "budget-model".to_owned()]
    );
}
