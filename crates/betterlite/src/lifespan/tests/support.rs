use std::collections::BTreeMap;
use std::error::Error;
use std::io;
use std::sync::Arc;
use std::thread::Builder as ThreadBuilder;

use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_config::types::Config;
use betterlite_db::auth_reconnect::clock::SystemClock;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::db_lifecycle::HealthFailureReporter;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_cache::connect::{RedisCacheOptions, connect};
use betterlite_redis::redis_client_reuse::breaker::{BreakerAdmission, BreakerOpen};
use betterlite_redis::redis_client_reuse::breaker_gate::BreakerGate;
use betterlite_redis::redis_client_reuse::service_event::ServiceEvent;
use betterlite_redis::redis_client_reuse::service_hooks::ServiceHooks;
use betterlite_redis::redis_client_reuse::store::RedisClientStore;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::model::settings::RedisOverrides;
use betterlite_redis::redis_live_client::LiveClientFactory;
use clap::Parser;
use secrecy::{ExposeSecret as _, SecretString};

use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::ports::StepError;
use crate::proxy_state::ProxyState;
use crate::startup_checks::database_steps::lifecycle::LifecycleInputs;
use crate::startup_checks::database_steps::{OpenDatabase, open_database as open_lifecycle};

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn test_url() -> Option<SecretString> {
    Environment::parse_from(["lifespan-tests"])
        .url
        .map(SecretString::from)
}

pub(super) struct FixtureGuard(pub(super) Option<PostgresFixture>);

impl Drop for FixtureGuard {
    fn drop(&mut self) {
        let Some(fixture) = self.0.take() else {
            return;
        };
        let spawned = ThreadBuilder::new()
            .name("fixture-close".to_owned())
            .spawn(move || {
                let _closed = fixture.close();
            });
        if let Ok(handle) = spawned {
            let _joined = handle.join();
        }
    }
}

pub(super) struct OpenedForTest {
    pub(super) database: OpenDatabase,
    pub(super) guard: FixtureGuard,
}

async fn provision_test_fixture() -> Result<PostgresFixture, StepError> {
    let statements = catalog_statements(&PACKAGED_CATALOGS).unwrap();
    PostgresFixture::provision_with_statements(test_url().as_ref(), statements)
        .resolve()
        .await
        .map_err(|error| StepError::new("database_setup", io::Error::other(error.to_string())))
}

pub(super) async fn open_database(
    config: &Config,
    environment: &BTreeMap<String, String>,
    reporter: Arc<dyn HealthFailureReporter>,
) -> Result<OpenedForTest, StepError> {
    let fixture = provision_test_fixture().await?;
    let mut open_environment = environment.clone();
    open_environment.insert(
        "DATABASE_URL".to_owned(),
        fixture.options.url.expose_secret().to_owned(),
    );
    let inputs = LifecycleInputs {
        writer_generation: None,
        reader_generation: None,
        reporter,
        clock: Arc::new(SystemClock),
        health_check_disabled: true,
        reader: None,
        state: Arc::new(ProxyState::default()),
    };
    let opened = open_lifecycle(
        config,
        &open_environment,
        None,
        Arc::new(Availability::default()),
        inputs,
    )
    .await
    .map_err(|error| StepError::new("database_setup", io::Error::other(error.to_string())))?
    .ok_or_else(|| {
        StepError::new(
            "database_setup",
            io::Error::other("the database did not open"),
        )
    })?;
    Ok(OpenedForTest {
        database: opened,
        guard: FixtureGuard(Some(fixture)),
    })
}

pub(super) async fn dead_redis() -> RedisCache {
    let overrides: RedisOverrides =
        serde_json::from_str(r#"{"host":"127.0.0.1","port":1}"#).unwrap();
    let options = RedisCacheOptions {
        overrides,
        family: RedisCacheFamily::Standalone,
        namespace: None,
        default_ttl: 60,
        redis_flush_size: None,
        default_major_version: 7,
        factory: Arc::new(LiveClientFactory::new(None)),
        store: Arc::new(RedisClientStore::new()),
        hooks: Arc::new(NoHooks),
        gate: Arc::new(OpenGate),
    };
    let environment = BTreeMap::<String, String>::new();
    connect(options, &environment).await.unwrap()
}

struct NoHooks;

impl ServiceHooks for NoHooks {
    fn success(&self, _event: &ServiceEvent) {}

    fn failure(&self, _event: &ServiceEvent, _error: &(dyn Error + Send + Sync)) {}
}

pub(super) fn no_agents() -> Arc<AgentRegistry> {
    Arc::new(AgentRegistry::default())
}

pub(super) fn empty_handle() -> DatabaseHandle {
    DatabaseHandle {
        store: Arc::new(PostgresStore { pool: None }),
        availability: Arc::new(Availability::default()),
    }
}

struct OpenGate;

impl BreakerGate for OpenGate {
    fn enter(&self, _name: &'static str) -> Result<BreakerAdmission, BreakerOpen> {
        Ok(BreakerAdmission::from(0))
    }

    fn exit(&self, _admission: BreakerAdmission) {}

    fn record_failure(&self, _error: &(dyn Error + Send + Sync)) {}

    fn swallowed(&self, _admission: &BreakerAdmission, _error: &(dyn Error + Send + Sync)) {}
}
