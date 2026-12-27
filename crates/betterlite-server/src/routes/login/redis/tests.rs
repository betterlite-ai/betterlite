#![cfg(test)]
use super::{SetupError, redis_family};
use crate::routes::tests::state_for;
use crate::state::shared::redis::CacheEvents;
use betterlite_config::loader::ConfigLoader;
use betterlite_redis::redis_client_reuse::{
    service_event::ServiceEvent, service_hooks::ServiceHooks as _, transport::RedisCacheFamily,
};
use betterlite_redis_fixture::server::RedisFixture;
use rstest::rstest;
use std::collections::BTreeMap;
use std::fs::read_to_string;
use std::io::Error;
use std::sync::Arc;
use std::time::Duration;
use tempfile::NamedTempFile;
use tracing::subscriber::with_default;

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

#[rstest]
#[case::login("login Redis operation failed")]
#[case::routing_budgets("routing budget Redis operation failed")]
fn redis_failure_logs_without_credentials(#[case] message: &'static str) {
    let captured = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_writer(Arc::new(captured.reopen().unwrap()))
        .finish();
    with_default(subscriber, || {
        let event = ServiceEvent {
            call_type: "get",
            duration: Duration::ZERO,
            key: Some("secret-code".to_owned()),
        };
        CacheEvents(message).failure(&event, &Error::other("secret-password"));
    });
    let text = read_to_string(captured.path()).unwrap();
    assert!(text.contains(message));
    assert!(!text.contains("secret-code"));
    assert!(!text.contains("secret-password"));
}

#[tokio::test]
async fn inferred_redis_failure_falls_back() {
    let loader = ConfigLoader {
        lookup: BTreeMap::from([("REDIS_URL".to_owned(), "invalid-url".to_owned())]),
    };
    let inferred = loader.load("{}").unwrap();
    let state = state_for(&inferred);
    assert!(super::build(&state).await.unwrap().is_none());
    // an explicitly required Redis never falls back, so a client that cannot be built is an error
    let explicit = loader
        .load("general_settings: {coordination_redis: {url: invalid-url, max_connections: 0}}")
        .unwrap();
    let required = state_for(&explicit);
    assert!(matches!(
        super::build(&required).await,
        Err(SetupError::Connection(_))
    ));
}

#[rstest]
#[case::login("{}")]
#[case::routing_budgets("router_settings: {redis_url: os.environ/REDIS_URL}")]
#[tokio::test]
async fn inferred_redis_reachable_is_selected(#[case] source: &str) {
    let fixture = RedisFixture::start().await.unwrap();
    let config = ConfigLoader {
        lookup: BTreeMap::from([("REDIS_URL".to_owned(), fixture.as_ref().to_owned())]),
    }
    .load(source)
    .unwrap();
    let state = state_for(&config);
    let cache = super::build(&state).await.unwrap().unwrap();
    assert!(cache.admin.ping(None).await.unwrap());
}
