#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite::lifespan::ports::RealProxyServe;
use betterlite::lifespan::shutdown::{ShutdownInputs, stop};
use betterlite::lifespan::started::Started;
use betterlite::lifespan::{LifespanInputs, startup};
use betterlite::proxy_cli::deps::production_parts;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::catalog_source::LOCAL_MODEL_COST_MAP_ENV;
use betterlite_config::sections::settings::JsonValue;
use betterlite_postgres_fixture::{connection::PostgresFixture, pinned_schema};
use betterlite_server::proxy_logging::state::callbacks::callbacks;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_mcp::proxy_config_state::database::ConfigStateDatabase as _;
use betterlite_server_ops::config_fields::rows::{OwnedConfigDatabase, RedisParamChangePublisher};
use betterlite_server_ops::search_settings_routes::decode::SearchKind;
use clap::Parser;
use secrecy::{ExposeSecret as _, SecretString};

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

const CONFIG: &str = "
general_settings:
  master_key: sk-config-admin
  disable_model_info_refresh: true
  store_model_in_db: true
model_list:
  - model_name: fast
    litellm_params:
      model: openai/gpt-4o
";

fn inputs(database: &PostgresFixture) -> LifespanInputs {
    let parts = production_parts(Arc::new(RealProxyServe));
    let environment = BTreeMap::from([
        (
            "DATABASE_URL".to_owned(),
            database.options.url.expose_secret().to_owned(),
        ),
        (
            "DISABLE_PRISMA_HEALTH_CHECK_ON_STARTUP".to_owned(),
            "true".to_owned(),
        ),
        (LOCAL_MODEL_COST_MAP_ENV.to_owned(), "True".to_owned()),
    ]);
    let loader = ConfigLoader {
        lookup: environment.clone(),
    };
    LifespanInputs {
        config: loader.load(CONFIG).unwrap(),
        loaded_config_path: None,
        environment,
        host: "127.0.0.1".to_owned(),
        port: 4000,
        output: Box::new(Vec::<u8>::new()),
        stderr: Box::new(Vec::<u8>::new()),
        python_hooks: Arc::new(PythonHooks::new(None)),
        startup_hooks: None,
        semantic_filter: None,
        semantic_filter_router: None,
        stored_secret_counter: None,
        startup: parts.startup.unwrap(),
        shutdown: parts.shutdown.unwrap(),
        serve: parts.serve.unwrap(),
    }
}

async fn save_settings(started: &Started) {
    let sync = &started.config_sync.shared;
    let database = OwnedConfigDatabase {
        store: Arc::clone(&started.database.as_ref().unwrap().store),
        cipher: Arc::clone(&sync.cipher),
        config_cache: Arc::clone(&sync.config_cache),
        config_ttl_seconds: sync.config_ttl_seconds,
        publisher: RedisParamChangePublisher { cache: None },
    };
    let general = serde_json::from_str(r#"{"supported_db_objects":["models"]}"#).unwrap();
    let router = serde_json::from_str(r#"{"routing_strategy":"least-busy"}"#).unwrap();
    let settings =
        serde_json::from_str(r#"{"websearch_interception_params":{"enabled":true}}"#).unwrap();
    database
        .insert_config(&[
            ("general_settings".to_owned(), general),
            ("router_settings".to_owned(), router),
            ("litellm_settings".to_owned(), settings),
        ])
        .await
        .unwrap();
}

async fn has_websearch(started: &Started) -> bool {
    callbacks(&started.proxy_logging)
        .await
        .iter()
        .any(|callback| callback.class_name() == "WebSearchInterceptionLogger")
}

#[tokio::test]
async fn oneshot_lifespan_publishes_applied_router_and_explicit_search_reloads() {
    let url = Environment::parse_from(["config-admin"])
        .url
        .map(SecretString::from);
    let statements = pinned_schema::statements().await.unwrap();
    let database = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let mut launch = inputs(&database);
    let started = startup::start(&mut launch).await.unwrap().started;
    save_settings(&started).await;
    let deployments = &started.model_sync.sync_port;
    deployments.add_deployment().await;
    let applied = deployments.router_settings().unwrap();
    assert_eq!(
        applied.values.get("routing_strategy"),
        Some(&JsonValue::from("least-busy"))
    );
    assert!(!has_websearch(&started).await);
    let reload = started.config_sync.shared.search_reload.as_ref().unwrap();
    reload.reload(SearchKind::WebSearch).await.unwrap();
    assert!(has_websearch(&started).await);
    let shutdown = ShutdownInputs {
        steps: launch.shutdown.as_ref(),
        python_hooks: launch.python_hooks.as_ref(),
    };
    stop(shutdown, started).await.unwrap();
    database.close_async().await.unwrap();
}
