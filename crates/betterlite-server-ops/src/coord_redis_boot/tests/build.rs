#![cfg(test)]

use std::time::Duration;

use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::model::nodes::ClusterNodeConfig;
use betterlite_test_ports::refused_port::RefusedPort;
use futures_util::future::join;
use secrecy::ExposeSecret as _;
use tokio::io::AsyncReadExt as _;
use tokio::net::TcpListener;
use tokio::time::timeout;

use super::live_reads::working_cluster;
use super::support::{environment, live, no_environment, params, wiring};
use crate::coord_redis_boot::build::{
    build_from_live_environment, build_usage_redis, env_family, env_has_redis_target, usage_family,
};
use crate::coord_redis_boot::error::CoordRedisError;

fn environment_nodes(port: u16) -> String {
    format!(r#"[{{"host": "127.0.0.1", "port": {port}}}]"#)
}

#[test]
fn usage_family_prefers_params_nodes_over_environment() {
    let block = params(r#"{"startup_nodes": [{"host": "10.0.0.1", "port": 6379}]}"#);
    let env = environment(&[("REDIS_CLUSTER_NODES", "not json")]);
    let family = usage_family(&block, &env).expect("the family resolves");
    assert_eq!(family, RedisCacheFamily::Cluster);
}

#[test]
fn usage_family_keeps_an_empty_params_list_plain() {
    let block = params(r#"{"host": "127.0.0.1", "startup_nodes": []}"#);
    let env = environment(&[("REDIS_CLUSTER_NODES", &environment_nodes(6380))]);
    let family = usage_family(&block, &env).expect("the family resolves");
    assert_eq!(family, RedisCacheFamily::Standalone);
}

#[test]
fn usage_family_reads_environment_nodes_when_params_have_none() {
    let block = params(r#"{"host": "127.0.0.1"}"#);
    let env = environment(&[("REDIS_CLUSTER_NODES", &environment_nodes(6380))]);
    let family = usage_family(&block, &env).expect("the family resolves");
    assert_eq!(family, RedisCacheFamily::Cluster);
}

#[test]
fn usage_family_keeps_an_empty_environment_list_plain() {
    let block = params(r#"{"host": "127.0.0.1"}"#);
    let empty = environment(&[("REDIS_CLUSTER_NODES", "[]")]);
    assert_eq!(
        usage_family(&block, &empty).expect("an empty list resolves"),
        RedisCacheFamily::Standalone
    );
    let null = environment(&[("REDIS_CLUSTER_NODES", "null")]);
    assert_eq!(
        usage_family(&block, &null).expect("a null resolves"),
        RedisCacheFamily::Standalone
    );
}

#[test]
fn usage_family_keeps_a_boolean_environment_text_plain() {
    let block = params(r#"{"host": "127.0.0.1"}"#);
    let env = environment(&[("REDIS_CLUSTER_NODES", "true")]);
    let family = usage_family(&block, &env).expect("a boolean text names no nodes");
    assert_eq!(family, RedisCacheFamily::Standalone);
}

#[test]
fn usage_family_keeps_a_false_json_value_plain() {
    let block = params(r#"{"host": "127.0.0.1"}"#);
    let zero = environment(&[("REDIS_CLUSTER_NODES", "0")]);
    assert_eq!(
        usage_family(&block, &zero).expect("zero is falsy"),
        RedisCacheFamily::Standalone
    );
    let object = environment(&[("REDIS_CLUSTER_NODES", "{}")]);
    assert_eq!(
        usage_family(&block, &object).expect("an empty object is falsy"),
        RedisCacheFamily::Standalone
    );
}

#[test]
fn usage_family_keeps_an_empty_environment_string_plain() {
    let block = params(r#"{"host": "127.0.0.1"}"#);
    let env = environment(&[("REDIS_CLUSTER_NODES", r#""""#)]);
    let family = usage_family(&block, &env).expect("an empty string is falsy");
    assert_eq!(family, RedisCacheFamily::Standalone);
}

#[test]
fn usage_family_rejects_a_malformed_environment_list() {
    let block = params(r#"{"host": "127.0.0.1"}"#);
    let env = environment(&[("REDIS_CLUSTER_NODES", "not json")]);
    let error = usage_family(&block, &env).expect_err("the list does not parse");
    assert!(matches!(error, CoordRedisError::ClusterNodes { .. }));
    assert!(
        error
            .to_string()
            .starts_with("REDIS_CLUSTER_NODES is not valid JSON: ")
    );
}

#[test]
fn env_has_redis_target_reads_host_and_url() {
    let host = environment(&[("REDIS_HOST", "redis.internal")]);
    assert!(env_has_redis_target(&host));
    let url = environment(&[("REDIS_URL", "redis://redis.internal:6379")]);
    assert!(env_has_redis_target(&url));
    let empty_host = environment(&[("REDIS_HOST", "")]);
    assert!(env_has_redis_target(&empty_host));
}

#[test]
fn env_has_redis_target_reads_the_node_lists() {
    let cluster = environment(&[("REDIS_CLUSTER_NODES", &environment_nodes(6379))]);
    assert!(env_has_redis_target(&cluster));
    let sentinel = environment(&[("REDIS_SENTINEL_NODES", r#"[["127.0.0.1", 26379]]"#)]);
    assert!(env_has_redis_target(&sentinel));
}

#[test]
fn env_has_redis_target_ignores_other_redis_variables() {
    let env = environment(&[
        ("REDIS_PORT", "6379"),
        ("REDIS_PASSWORD", "secret"),
        ("REDIS_DB", "1"),
        ("REDIS_USERNAME", "proxy"),
    ]);
    assert!(!env_has_redis_target(&env));
    assert!(!env_has_redis_target(&no_environment()));
}

#[test]
fn env_has_redis_target_ignores_boolean_node_texts() {
    let cluster = environment(&[("REDIS_CLUSTER_NODES", "TRUE")]);
    assert!(!env_has_redis_target(&cluster));
    let sentinel = environment(&[("REDIS_SENTINEL_NODES", "false")]);
    assert!(!env_has_redis_target(&sentinel));
}

#[tokio::test]
async fn build_usage_redis_builds_a_plain_client() {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let block = params(&format!(r#"{{"host": "127.0.0.1", "port": {port}}}"#));
    let cache = build_usage_redis(&block, &wiring(), &live(no_environment()))
        .await
        .expect("the plain client builds");
    assert_eq!(cache.transport.family, RedisCacheFamily::Standalone);
    assert_eq!(cache.transport.settings.host.as_deref(), Some("127.0.0.1"));
    assert_eq!(cache.transport.settings.port, Some(i64::from(port)));
}

async fn withhold_auth_reply(listener: &TcpListener) {
    let (stream, _peer) = listener.accept().await.unwrap();
    let mut setup = String::new();
    stream.take(4096).read_to_string(&mut setup).await.unwrap();
    assert!(setup.lines().any(|line| line == "AUTH"));
}

#[tokio::test]
async fn build_usage_redis_closes_stalled_info_and_both_ping_connections() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let block = params(&format!(
        r#"{{"host":"127.0.0.1","port":{port},"password":"test-only","socket_connect_timeout":0.2,"socket_timeout":5}}"#
    ));
    let wire = wiring();
    let secrets = live(no_environment());
    let build = build_usage_redis(&block, &wire, &secrets);
    let stalled = async {
        withhold_auth_reply(&listener).await;
        join(
            withhold_auth_reply(&listener),
            withhold_auth_reply(&listener),
        )
        .await;
    };
    let (cache, ()) = timeout(Duration::from_secs(2), join(build, stalled))
        .await
        .expect("INFO and health setup must each release their socket");
    assert_eq!(
        cache.unwrap().redis_major_version,
        wire.default_major_version
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn build_usage_redis_bounds_a_full_unix_accept_queue() {
    use std::io::ErrorKind;

    use tempfile::tempdir;
    use tokio::net::{UnixSocket, UnixStream};

    let directory = tempdir().unwrap();
    let path = directory.path().join("redis.sock");
    let socket = UnixSocket::new_stream().unwrap();
    socket.bind(&path).unwrap();
    // Linux admits one pending connection even with a zero backlog.
    let _listener = socket.listen(0).unwrap();
    let _queued = UnixStream::connect(&path).await.unwrap();
    let full = UnixStream::connect(&path).await.unwrap_err();
    assert_eq!(full.kind(), ErrorKind::WouldBlock);
    let config = params(&format!(
        r#"{{"url":"redis+unix://{}","socket_connect_timeout":0.1,"socket_timeout":5}}"#,
        path.display()
    ));
    let wire = wiring();
    let secrets = live(no_environment());
    let build = build_usage_redis(&config, &wire, &secrets);
    let cache = timeout(Duration::from_millis(500), build)
        .await
        .expect("a full queue must not block the startup probe")
        .unwrap();
    assert_eq!(cache.redis_major_version, wire.default_major_version);
}

#[tokio::test]
async fn build_usage_redis_builds_a_cluster_client() {
    let (mut tasks, port) = working_cluster().await;
    let text = format!(r#"{{"startup_nodes": [{{"host": "127.0.0.1", "port": {port}}}]}}"#);
    let cache = build_usage_redis(&params(&text), &wiring(), &live(no_environment()))
        .await
        .expect("the cluster client builds");
    assert_eq!(cache.transport.family, RedisCacheFamily::Cluster);
    assert_eq!(
        cache.transport.settings.startup_nodes,
        Some(vec![ClusterNodeConfig {
            host: "127.0.0.1".to_owned(),
            port: i64::from(port),
        }])
    );
    tasks.shutdown().await;
}

#[tokio::test]
async fn build_usage_redis_takes_the_cluster_from_the_environment() {
    let (mut tasks, port) = working_cluster().await;
    let block = params(&format!(r#"{{"host": "127.0.0.1", "port": {port}}}"#));
    let env = environment(&[("REDIS_CLUSTER_NODES", &environment_nodes(port))]);
    let cache = build_usage_redis(&block, &wiring(), &live(env))
        .await
        .expect("the cluster client builds from the environment nodes");
    assert_eq!(cache.transport.family, RedisCacheFamily::Cluster);
    assert_eq!(
        cache.transport.settings.startup_nodes,
        Some(vec![ClusterNodeConfig {
            host: "127.0.0.1".to_owned(),
            port: i64::from(port),
        }])
    );
    tasks.shutdown().await;
}

#[tokio::test]
async fn build_usage_redis_reads_the_namespace_and_flush_size() {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let text = format!(
        r#"{{"host": "127.0.0.1", "port": {port}, "namespace": "coordination", "redis_flush_size": 50}}"#
    );
    let cache = build_usage_redis(&params(&text), &wiring(), &live(no_environment()))
        .await
        .expect("the cache-level options stay out of the client settings");
    assert_eq!(cache.namespace.as_deref(), Some("coordination"));
    assert_eq!(cache.transport.settings.host.as_deref(), Some("127.0.0.1"));
}

#[tokio::test]
async fn build_usage_redis_rejects_an_unknown_option() {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let text = format!(r#"{{"host": "127.0.0.1", "port": {port}, "bogus_option": 1}}"#);
    let error = build_usage_redis(&params(&text), &wiring(), &live(no_environment()))
        .await
        .err()
        .expect("a plain client has no such option");
    assert!(matches!(error, CoordRedisError::Build(_)));
}

#[tokio::test]
async fn build_usage_redis_drops_null_parameters() {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let block = params(&format!(
        r#"{{"host": "127.0.0.1", "port": {port}, "unsupported_option": null}}"#
    ));
    let cache = build_usage_redis(&block, &wiring(), &live(no_environment()))
        .await
        .expect("a null parameter never reaches the Redis client");
    assert_eq!(cache.transport.settings.port, Some(i64::from(port)));
}

#[tokio::test]
async fn build_from_env_returns_none_without_a_target() {
    let env = environment(&[("REDIS_PORT", "6380"), ("REDIS_SOCKET_TIMEOUT", "invalid")]);
    let cache = build_from_live_environment(&wiring(), &live(env))
        .await
        .expect("no target is not an error");
    assert!(cache.is_none());
}

#[tokio::test]
async fn build_from_env_builds_from_the_environment() {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let env = environment(&[
        ("REDIS_HOST", "127.0.0.1"),
        ("REDIS_PORT", &port.to_string()),
        ("REDIS_SOCKET_TIMEOUT", "1"),
        ("REDIS_SOCKET_CONNECT_TIMEOUT", "1"),
    ]);
    let cache = build_from_live_environment(&wiring(), &live(env))
        .await
        .expect("the environment client builds")
        .expect("the environment names a target");
    assert_eq!(cache.transport.family, RedisCacheFamily::Standalone);
    assert_eq!(cache.transport.settings.host.as_deref(), Some("127.0.0.1"));
    assert_eq!(cache.transport.settings.port, Some(i64::from(port)));
}

#[tokio::test]
async fn build_from_env_honors_a_configured_socket_timeout() {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let env = environment(&[
        ("REDIS_HOST", "127.0.0.1"),
        ("REDIS_PORT", &port.to_string()),
        ("REDIS_SOCKET_TIMEOUT", "1.5"),
    ]);
    let cache = build_from_live_environment(&wiring(), &live(env))
        .await
        .expect("the environment client builds")
        .expect("the environment names a target");
    assert_eq!(cache.transport.settings.socket_timeout, Some(1.5_f64));
}

#[tokio::test]
async fn build_from_env_rejects_a_malformed_socket_timeout() {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let env = environment(&[
        ("REDIS_HOST", "127.0.0.1"),
        ("REDIS_PORT", &port.to_string()),
        ("REDIS_SOCKET_TIMEOUT", "soon"),
    ]);
    let error = build_from_live_environment(&wiring(), &live(env))
        .await
        .err()
        .expect("the timeout text does not parse");
    assert!(matches!(error, CoordRedisError::Build(_)));
    assert!(
        error.to_string().contains("REDIS_SOCKET_TIMEOUT"),
        "{error}"
    );
}

#[tokio::test]
async fn build_from_env_keeps_the_default_socket_timeout_when_unset() {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let env = environment(&[
        ("REDIS_HOST", "127.0.0.1"),
        ("REDIS_PORT", &port.to_string()),
    ]);
    let cache = build_from_live_environment(&wiring(), &live(env))
        .await
        .expect("the environment client builds")
        .expect("the environment names a target");
    assert_eq!(cache.transport.settings.socket_timeout, Some(5.0_f64));
}

#[tokio::test]
async fn build_from_env_keeps_the_default_socket_timeout_for_an_empty_value() {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let env = environment(&[
        ("REDIS_HOST", "127.0.0.1"),
        ("REDIS_PORT", &port.to_string()),
        ("REDIS_SOCKET_TIMEOUT", ""),
    ]);
    let cache = build_from_live_environment(&wiring(), &live(env))
        .await
        .expect("an empty timeout counts as unset")
        .expect("the environment names a target");
    assert_eq!(cache.transport.settings.socket_timeout, Some(5.0_f64));
}

// RedisCache's own socket_timeout default of 5.0 overrides REDIS_SOCKET_TIMEOUT on the block path, the way litellm's signature default does.
#[tokio::test]
async fn build_usage_redis_keeps_the_cache_default_timeout_over_the_environment() {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let block = params(&format!(r#"{{"host": "127.0.0.1", "port": {port}}}"#));
    let env = environment(&[("REDIS_SOCKET_TIMEOUT", "2.5")]);
    let cache = build_usage_redis(&block, &wiring(), &live(env))
        .await
        .expect("the block client builds");
    assert_eq!(cache.transport.settings.socket_timeout, Some(5.0_f64));
}

#[tokio::test]
async fn build_usage_redis_keeps_the_credentials_secret() {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let text = format!(
        r#"{{"host": "127.0.0.1", "port": {port}, "password": "s3cr3t", "sentinel_password": "sentinel"}}"#
    );
    let cache = build_usage_redis(&params(&text), &wiring(), &live(no_environment()))
        .await
        .expect("the cache builds with its credentials");
    let password = cache
        .transport
        .settings
        .password
        .as_ref()
        .expect("the password reaches the client");
    assert_eq!(password.expose_secret(), "s3cr3t");
    let sentinel = cache
        .transport
        .settings
        .sentinel_password
        .as_ref()
        .expect("the sentinel password reaches the client");
    assert_eq!(sentinel.expose_secret(), "sentinel");
}

#[tokio::test]
async fn build_from_env_builds_a_cluster_from_environment_nodes() {
    let (mut tasks, port) = working_cluster().await;
    let env = environment(&[("REDIS_CLUSTER_NODES", &environment_nodes(port))]);
    let cache = build_from_live_environment(&wiring(), &live(env))
        .await
        .expect("the environment cluster builds")
        .expect("the node list names a target");
    assert_eq!(cache.transport.family, RedisCacheFamily::Cluster);
    tasks.shutdown().await;
}

#[tokio::test]
async fn build_from_env_reports_a_malformed_node_list() {
    let env = environment(&[("REDIS_CLUSTER_NODES", "not json")]);
    let error = build_from_live_environment(&wiring(), &live(env))
        .await
        .err()
        .expect("the node list does not parse");
    assert!(matches!(error, CoordRedisError::ClusterNodes { .. }));
}

#[test]
fn env_family_reads_the_environment_on_its_own() {
    let env = environment(&[("REDIS_CLUSTER_NODES", &environment_nodes(6379))]);
    assert_eq!(
        env_family(&env).expect("the environment nodes parse"),
        RedisCacheFamily::Cluster
    );
    assert_eq!(
        env_family(&no_environment()).expect("an empty environment is plain"),
        RedisCacheFamily::Standalone
    );
}

#[tokio::test]
async fn build_from_live_environment_reads_a_late_redis_host() {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let secrets = live(no_environment());
    let handed = secrets.clone();
    secrets.environment.lock().await.extend(environment(&[
        ("REDIS_HOST", "127.0.0.1"),
        ("REDIS_PORT", &port.to_string()),
    ]));
    let cache = build_from_live_environment(&wiring(), &handed)
        .await
        .expect("the live environment client builds")
        .expect("the live environment names a target");
    assert_eq!(cache.transport.settings.host.as_deref(), Some("127.0.0.1"));
    assert_eq!(cache.transport.settings.port, Some(i64::from(port)));
}

#[tokio::test]
async fn build_from_live_environment_without_a_target_returns_none() {
    let cache = build_from_live_environment(&wiring(), &live(no_environment()))
        .await
        .expect("no target is not an error");
    assert!(cache.is_none());
}
