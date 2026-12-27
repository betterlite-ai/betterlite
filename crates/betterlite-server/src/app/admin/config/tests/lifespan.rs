#![cfg(test)]

mod launch;

use launch::{CONFIG, inputs};
use std::sync::Arc;

use betterlite::lifespan::shutdown::{ShutdownInputs, stop};
use betterlite::lifespan::started::Started;
use betterlite::lifespan::startup;
use betterlite_config::sections::settings::JsonValue;
use betterlite_postgres_fixture::{connection::PostgresFixture, pinned_schema};
use betterlite_server::proxy_logging::state::callbacks::callbacks;
use betterlite_server_mcp::proxy_config_state::database::ConfigStateDatabase as _;
use betterlite_server_ops::config_fields::rows::{OwnedConfigDatabase, RedisParamChangePublisher};
use betterlite_server_ops::search_settings_routes::decode::SearchKind;
use clap::Parser;
use secrecy::SecretString;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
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
    let directory = tempfile::tempdir().unwrap();
    let mut launch = inputs(&database, &directory, CONFIG);
    let started = Box::pin(startup::start(&mut launch)).await.unwrap().started;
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
