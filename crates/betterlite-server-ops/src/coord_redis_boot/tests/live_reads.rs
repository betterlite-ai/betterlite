#![cfg(test)]

use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::secret_reads::ENVIRONMENT_KWARGS;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_test_ports::refused_port::RefusedPort;
use secrecy::ExposeSecret as _;
use tokio::sync::Mutex as AsyncMutex;

use super::support::{
    PingOutcome, RecordingCaches, RecordingProbe, block, environment, params, reader, settings,
    wiring,
};
use crate::coord_redis_boot::attach::UsageAttach;
use crate::coord_redis_boot::build::usage_reads;
use crate::coord_redis_boot::env_refs::{ReferenceRead, resolve_params};
use crate::coord_redis_boot::error::CoordRedisError;
use crate::coord_redis_boot::init::{buffer_redis, init_env_fallback, init_from_db};
use crate::coord_redis_boot::settings::CoordinationLitellmSettings;

fn live(
    manager: &Arc<RecordingReader>,
    hosted_keys: Option<Vec<String>>,
    pairs: &[(&str, &str)],
) -> LiveSecrets {
    live_with_reader(
        Arc::clone(manager),
        hosted_keys,
        Arc::new(AsyncMutex::new(environment(pairs))),
    )
}

fn attach_of(caches: &RecordingCaches) -> UsageAttach<'_> {
    UsageAttach {
        caches: caches.usage(),
        default_redis_ttl: Some(120.0_f64),
    }
}

#[tokio::test]
async fn live_resolve_params_reads_a_manager_held_password() {
    let manager = reader(&[("COORD_PASSWORD", "from-the-manager")]);
    let secrets = live(&manager, None, &[("COORD_PASSWORD", "from-the-env")]);
    let text = r#"{"host": "h", "password": "os.environ/COORD_PASSWORD"}"#;
    let params = resolve_params(&block(text), &secrets, ReferenceRead::Secret)
        .await
        .expect("the manager-held password resolves");
    let password = params.password.expect("the password is set");
    assert_eq!(password.expose_secret(), "from-the-manager");
    let recorded = manager.reads.lock().unwrap().clone();
    assert_eq!(recorded, vec!["COORD_PASSWORD".to_owned()]);
}

// get_secret reads a manager answer through ast.literal_eval, so "True" comes back as a bool
#[tokio::test]
async fn live_boolean_answers_fail_a_credential_and_set_a_flag() {
    let manager = reader(&[("COORD_PASSWORD", "True"), ("COORD_SSL", "True")]);
    let secrets = live(&manager, None, &[]);
    let password = r#"{"host": "h", "password": "os.environ/COORD_PASSWORD"}"#;
    let error = resolve_params(&block(password), &secrets, ReferenceRead::Secret)
        .await
        .expect_err("a boolean password is not text");
    assert!(matches!(error, CoordRedisError::Params(_)));
    assert!(error.to_string().contains("password"), "{error}");
    let flag = r#"{"host": "h", "ssl": "os.environ/COORD_SSL"}"#;
    let params = resolve_params(&block(flag), &secrets, ReferenceRead::Secret)
        .await
        .expect("a boolean ssl resolves");
    assert_eq!(params.ssl, Some(true));
}

#[tokio::test]
async fn live_usage_reads_ask_for_every_redis_name() {
    let manager = reader(&[("REDIS_PASSWORD", "manager-password")]);
    let secrets = live(&manager, None, &[("REDIS_PASSWORD", "map-password")]);
    let (copy, family) = usage_reads(&params(r#"{"host": "127.0.0.1", "port": 6379}"#), &secrets)
        .await
        .expect("the reads resolve");
    assert_eq!(family, RedisCacheFamily::Standalone);
    assert_eq!(
        copy.get("REDIS_PASSWORD").map(String::as_str),
        Some("manager-password")
    );
    let recorded: BTreeSet<String> = manager.reads.lock().unwrap().iter().cloned().collect();
    let expected: BTreeSet<String> = ENVIRONMENT_KWARGS
        .iter()
        .map(|kwarg| format!("REDIS_{}", kwarg.to_uppercase()))
        .chain(["REDIS_CLUSTER_NODES".to_owned()])
        .collect();
    let missing: Vec<&String> = expected.difference(&recorded).collect();
    assert!(missing.is_empty(), "never read: {missing:?}");
}

#[tokio::test]
async fn live_usage_reads_answer_the_cluster_family_for_startup_nodes() {
    let manager = reader(&[]);
    let secrets = live(&manager, None, &[]);
    let nodes = params(r#"{"startup_nodes": [{"host": "127.0.0.1", "port": 7000}]}"#);
    let (_copy, family) = usage_reads(&nodes, &secrets)
        .await
        .expect("the reads resolve");
    assert_eq!(family, RedisCacheFamily::Cluster);
}

#[tokio::test]
async fn live_init_from_db_builds_a_reader_held_url() {
    let refused = RefusedPort::bind().unwrap();
    let url = format!("redis://127.0.0.1:{}", refused.address.port());
    let manager = reader(&[("COORD_URL", &url)]);
    let secrets = live(&manager, Some(vec!["COORD_URL".to_owned()]), &[]);
    let persisted = block(r#"{"url": "os.environ/COORD_URL"}"#);
    let caches = RecordingCaches::default();
    let litellm_settings = CoordinationLitellmSettings::default();
    let cache = init_from_db(
        Some(&persisted),
        &litellm_settings,
        &secrets,
        &wiring(),
        &attach_of(&caches),
    )
    .await
    .expect("the saved block builds")
    .expect("the saved url names a target");
    let built = cache
        .transport
        .settings
        .url
        .as_ref()
        .expect("the url is set");
    assert_eq!(built.expose_secret(), url);
    assert!(!caches.calls().is_empty());
}

#[tokio::test]
async fn live_env_fallback_attaches_a_manager_held_host() {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let manager = reader(&[("REDIS_HOST", "127.0.0.1")]);
    let hosted = Some(vec!["REDIS_HOST".to_owned()]);
    let secrets = live(&manager, hosted, &[("REDIS_PORT", &port.to_string())]);
    let caches = RecordingCaches::default();
    let probe = RecordingProbe {
        outcome: PingOutcome::Reachable,
    };
    let litellm_settings = CoordinationLitellmSettings::default();
    let cache = init_env_fallback(
        &litellm_settings,
        &wiring(),
        &secrets,
        &probe,
        &attach_of(&caches),
    )
    .await
    .expect("the manager-held host builds a client");
    assert_eq!(cache.transport.settings.host.as_deref(), Some("127.0.0.1"));
    assert_eq!(cache.transport.settings.port, Some(i64::from(port)));
    assert!(!caches.calls().is_empty());
}

#[tokio::test]
async fn live_buffer_redis_builds_from_a_manager_held_host() {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let manager = reader(&[("REDIS_HOST", "127.0.0.1")]);
    let hosted = Some(vec!["REDIS_HOST".to_owned()]);
    let secrets = live(&manager, hosted, &[("REDIS_PORT", &port.to_string())]);
    let general = settings(r#"{"general_settings": {"use_redis_transaction_buffer": true}}"#)
        .general_settings;
    let redis = buffer_redis(&general, None, &wiring(), &secrets)
        .await
        .expect("the buffer client builds")
        .expect("the manager-held host names a target");
    assert_eq!(redis.transport.settings.host.as_deref(), Some("127.0.0.1"));
}

// once the manager is asked for every name, get_secret never falls back to the environment
#[tokio::test]
async fn live_a_host_only_the_map_holds_starts_no_fallback() {
    let manager = reader(&[]);
    let secrets = live(
        &manager,
        None,
        &[("REDIS_HOST", "127.0.0.1"), ("REDIS_PORT", "6379")],
    );
    let caches = RecordingCaches::default();
    let probe = RecordingProbe {
        outcome: PingOutcome::Reachable,
    };
    let litellm_settings = CoordinationLitellmSettings::default();
    let cache = init_env_fallback(
        &litellm_settings,
        &wiring(),
        &secrets,
        &probe,
        &attach_of(&caches),
    )
    .await;
    assert!(cache.is_none());
    assert!(caches.calls().is_empty());
    let recorded = manager.reads.lock().unwrap().clone();
    assert!(recorded.contains(&"REDIS_HOST".to_owned()));
}
