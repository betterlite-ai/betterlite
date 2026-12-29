#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use betterlite_redis::redis_cache_admin::RedisAdminError;
use betterlite_redis::redis_client_reuse::error::ClientReuseError;
use betterlite_redis::redis_live_client::LiveClientError;
use betterlite_secret_managers::secret_lookup::live::fake::live_with_reader;
use betterlite_test_ports::refused_port::RefusedPort;
use futures_util::future::join;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tracing::Level;

use super::manager;
use super::node::{redis_node, stall_startup_pings};
use crate::coord_redis_boot::attach::UsageAttach;
use crate::coord_redis_boot::init::{AdminPing, init_env_fallback};
use crate::coord_redis_boot::settings::CoordinationLitellmSettings;
use crate::coord_redis_boot::tests::support::{
    PingFailures, RecordingCaches, capture_async_logs, messages, params, warmed_usage_redis, wiring,
};
use crate::redis_cache_wiring::build::RedisCacheWiring;

fn recording_wiring() -> (RedisCacheWiring, Arc<PingFailures>) {
    let failures = Arc::new(PingFailures::default());
    let mut wire = wiring();
    wire.hooks = Arc::<PingFailures>::clone(&failures);
    (wire, failures)
}

#[test]
fn live_sentinel_rediscovery_redacts_the_typed_error() {
    let source = LiveClientError::NoSentinelMaster {
        service_name: "rediscovery-service".to_owned(),
    };
    let error = RedisAdminError::from(source);
    assert!(!error.to_string().contains("rediscovery-service"));
    assert!(!format!("{error:?}").contains("rediscovery-service"));
    assert!(matches!(
        error,
        RedisAdminError::LiveClient(LiveClientError::NoSentinelMaster { service_name }) if service_name == "[REDACTED]"
    ));
}

#[test]
fn live_discovery_redaction_preserves_unrelated_causes() {
    let source = ClientReuseError::Live(LiveClientError::CredentialSourceMissing);
    assert!(matches!(
        RedisAdminError::from(source),
        RedisAdminError::ClientReuse(ClientReuseError::Live(
            LiveClientError::CredentialSourceMissing
        ))
    ));
    let timeout = LiveClientError::InvalidSetting {
        field: "socket_timeout",
    };
    assert!(matches!(
        RedisAdminError::from(timeout),
        RedisAdminError::LiveClient(LiveClientError::InvalidSetting {
            field: "socket_timeout"
        })
    ));
}

#[tokio::test]
async fn live_startup_hides_the_manager_service_name_on_failed_sentinel_discovery() {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let config = params(&format!(r#"{{"sentinel_nodes":[["127.0.0.1",{port}]]}}"#));
    let service = "private-sentinel-service";
    let key = "REDIS_SERVICE_NAME";
    let reader = manager(&[(key, service)]);
    let secrets = live_with_reader(reader, Some(vec![key.to_owned()]), Arc::default());
    let (wire, failures) = recording_wiring();
    let (result, lines) = capture_async_logs(warmed_usage_redis(&config, &wire, &secrets)).await;
    let cache = result.unwrap();
    assert_eq!(
        cache.transport.settings.service_name.as_deref(),
        Some(service)
    );
    let diagnostic = "Redis startup connection failed (NoSentinelMaster)";
    let mut events = failures.0.lock().unwrap().clone();
    events.sort_unstable();
    assert_eq!(
        events,
        [
            ("async_ping", diagnostic.to_owned()),
            ("redis_sync_ping", diagnostic.to_owned()),
        ]
    );
    let errors = messages(&lines, Level::ERROR);
    assert_eq!(errors.len(), 2);
    assert!(errors.iter().all(|message| message.contains(diagnostic)));
    assert!(lines.iter().all(|line| !line.message.contains(service)));
}

#[tokio::test]
async fn live_sentinel_retry_hides_the_service_from_fallback_and_hooks() {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let service = "private-retry-service";
    let nodes = format!(r#"[["127.0.0.1",{port}]]"#);
    let reader = manager(&[
        ("REDIS_SENTINEL_NODES", &nodes),
        ("REDIS_SERVICE_NAME", service),
    ]);
    let secrets = live_with_reader(reader, None, Arc::default());
    let (wire, failures) = recording_wiring();
    let caches = RecordingCaches::default();
    let attach = UsageAttach {
        caches: caches.usage(),
        default_redis_ttl: None,
    };
    let (cache, lines) = capture_async_logs(init_env_fallback(
        &CoordinationLitellmSettings::default(),
        &wire,
        &secrets,
        &AdminPing,
        &attach,
    ))
    .await;
    assert!(cache.is_none());
    assert!(caches.calls().is_empty());
    assert!(
        messages(&lines, Level::WARN)
            .iter()
            .any(|line| line.contains("not reachable"))
    );
    assert!(lines.iter().all(|line| !line.message.contains(service)));
    let events = failures.0.lock().unwrap();
    assert_eq!(events.len(), 3);
    assert!(
        events
            .iter()
            .any(|(call, message)| *call == "async_ping" && message.contains("[REDACTED]"))
    );
    assert!(events.iter().all(|(_, message)| !message.contains(service)));
}

async fn attached_fallback_failures(port: u16) -> Arc<PingFailures> {
    let reader = manager(&[
        ("REDIS_HOST", "127.0.0.1"),
        ("REDIS_PORT", &port.to_string()),
        ("REDIS_SOCKET_TIMEOUT", "0.3"),
    ]);
    let secrets = live_with_reader(reader, None, Arc::default());
    let (wire, failures) = recording_wiring();
    let caches = RecordingCaches::default();
    let attach = UsageAttach {
        caches: caches.usage(),
        default_redis_ttl: None,
    };
    let cache = init_env_fallback(
        &CoordinationLitellmSettings::default(),
        &wire,
        &secrets,
        &AdminPing,
        &attach,
    )
    .await
    .expect("the fallback PING gets its full response timeout");
    assert!(Arc::ptr_eq(&cache, &caches.spend.caches()[0]));
    failures
}

#[tokio::test]
async fn live_fallback_attaches_when_each_startup_ping_fits_the_response_timeout() {
    let mut tasks = JoinSet::new();
    let port = redis_node(&mut tasks, Duration::ZERO, Duration::from_millis(250)).await;
    let failures = attached_fallback_failures(port).await;
    tasks.shutdown().await;
    assert!(failures.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn live_fallback_handles_late_startup_replies_on_the_shared_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let startup = attached_fallback_failures(port);
    let (failures, ()) = timeout(
        Duration::from_secs(3),
        join(startup, stall_startup_pings(&listener)),
    )
    .await
    .expect("the fallback PING gets its own reply");
    let mut events = failures.0.lock().unwrap();
    events.sort_unstable();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].0, "async_ping");
    assert_eq!(events[1].0, "redis_sync_ping");
}
