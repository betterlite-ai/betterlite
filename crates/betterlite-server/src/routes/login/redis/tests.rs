#![cfg(test)]
use super::{LoginCacheEvents, redis_family};
use betterlite_config::loader::ConfigLoader;
use betterlite_redis::redis_client_reuse::{
    service_event::ServiceEvent, service_hooks::ServiceHooks as _, transport::RedisCacheFamily,
};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[test]
fn redis_family_selection() {
    let loader = ConfigLoader {
        lookup: BTreeMap::from([(
            "REDIS_CLUSTER_NODES".to_owned(),
            r#"[{"host":"redis","port":6379}]"#.to_owned(),
        )]),
    };
    let inferred = loader.load("{}").unwrap();
    assert_eq!(
        redis_family(&inferred.sections.login_routes).unwrap(),
        RedisCacheFamily::Cluster
    );
    let explicit = loader
        .load("general_settings: {coordination_redis: {startup_nodes: []}}")
        .unwrap();
    assert_eq!(
        redis_family(&explicit.sections.login_routes).unwrap(),
        RedisCacheFamily::Standalone
    );
}

#[test]
fn redis_failure_logs_without_credentials() {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_writer(Arc::clone(&captured))
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        let event = ServiceEvent {
            call_type: "get",
            duration: Duration::ZERO,
            key: Some("secret-code".to_owned()),
        };
        LoginCacheEvents.failure(&event, &std::io::Error::other("secret-password"));
    });
    let bytes = captured.lock().unwrap();
    let text = std::str::from_utf8(&bytes).unwrap();
    assert!(text.contains("login Redis operation failed"));
    assert!(!text.contains("secret-code"));
    assert!(!text.contains("secret-password"));
}
