#![cfg(test)]

mod discovery;
mod options;
mod probes;

use std::collections::VecDeque;
use std::pin::pin;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_client_factories::RedisClient;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::error::RedisSettingsError;
use betterlite_redis::redis_connection_settings::model::nodes::ClusterNodeConfig;
use betterlite_redis::redis_connection_settings::model::scalars::PassthroughValue;
use betterlite_redis::redis_connection_settings::model::settings::{ClientKind, RedisOverrides};
use betterlite_redis::redis_connection_settings::resolve::{ClientMode, resolve_redis_kwargs};
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::live_with_reader;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::protocols::ManagerSecretReader;
use betterlite_secret_managers::secret_read_dispatch::protocols::ReaderFuture;
use betterlite_test_ports::refused_port::RefusedPort;
use futures_util::future::{Either, join, select};
use futures_util::{FutureExt as _, SinkExt as _, StreamExt as _};
use redis::{Value, ValueCodec, cmd, from_redis_value};
use rstest::rstest;
use secrecy::ExposeSecret as _;
use secrecy::SecretString;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_util::codec::Framed;
use tracing::Level;

use super::node::{
    answer_slots, await_command, fill_store, redis_node, repeat_slots, single_use_seed,
};
use super::{forward_connections, manager, password_only_redis, working_cluster};
use crate::coord_redis_boot::attach::UsageAttach;
use crate::coord_redis_boot::build::seeds::recheck_cluster;
use crate::coord_redis_boot::build::{REDIS_CLUSTER_NODES, build_from_live_environment};
use crate::coord_redis_boot::error::CoordRedisError;
use crate::coord_redis_boot::init::{buffer_redis, init_env_fallback};
use crate::coord_redis_boot::settings::CoordinationLitellmSettings;
use crate::coord_redis_boot::tests::support::{
    PingFailures, PingOutcome, RecordingCaches, RecordingProbe, capture_async_logs,
    connection_verdict, environment, messages, params, settings, target, warmed_usage_redis,
    wiring,
};

struct Rotation {
    replies: Mutex<VecDeque<Option<String>>>,
    reads: Mutex<Vec<String>>,
}

impl ManagerSecretReader for Rotation {
    fn read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
    ) -> ReaderFuture<'borrowed> {
        Box::pin(async move {
            self.reads
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(secret_name.to_owned());
            self.replies
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop_front()?
                .map(SecretString::from)
        })
    }
}

fn rotation(name: &str, replies: &[Option<&str>]) -> (LiveSecrets, Arc<Rotation>) {
    let reader = Arc::new(Rotation {
        replies: Mutex::new(
            replies
                .iter()
                .map(|value| value.map(str::to_owned))
                .collect(),
        ),
        reads: Mutex::default(),
    });
    let secrets = live_with_reader(manager(&[]), Some(vec![name.to_owned()]), Arc::default());
    let mut state = secrets.lookup.manager.write().unwrap();
    let active = Arc::make_mut(state.as_mut().unwrap());
    active.client = SecretManagerClient::Vault(Arc::<Rotation>::clone(&reader));
    drop(state);
    (secrets, reader)
}

fn seeds(port: u16) -> String {
    let node = ClusterNodeConfig {
        host: "127.0.0.1".to_owned(),
        port: i64::from(port),
    };
    serde_json::to_string(&[node]).unwrap()
}

#[tokio::test]
async fn live_probe_follows_rotation() {
    let (mut tasks, port) = working_cluster().await;
    let refused = RefusedPort::bind().unwrap();
    let working = seeds(port);
    let dead = seeds(refused.address.port());
    let first = Some(working.as_str());
    let last = Some(dead.as_str());
    let replies = [None, first, first, first, last, last];
    let (secrets, reader) = rotation(REDIS_CLUSTER_NODES, &replies);
    let config = r#"{"host":"127.0.0.1"}"#;
    let response = connection_verdict(&secrets, config).await;
    assert_eq!(response.status, "unhealthy");
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        [REDIS_CLUSTER_NODES; 6]
    );

    let (live, _reader) = rotation(REDIS_CLUSTER_NODES, &replies);
    let cache = warmed_usage_redis(&params(config), &wiring(), &live)
        .await
        .unwrap();
    assert_eq!(cache.transport.family, RedisCacheFamily::Standalone);
    assert_eq!(cache.redis_major_version, 8);
    assert!(target(&cache).pool.is_none());
    let RedisClient::Cluster(record) = &target(&cache).record else {
        panic!("the final read still names a cluster");
    };
    assert_eq!(
        record.startup_nodes[0].port,
        i64::from(refused.address.port())
    );
    assert_eq!(record.health_check_interval, Some(25));
    assert_eq!(record.socket_keepalive, Some(true));
    assert!(record.isolation.is_some());
    cache.admin.ping(None).await.unwrap_err();
    let mut workers = JoinSet::new();
    workers.spawn_blocking(move || cache.admin.sync_ping(None));
    assert!(workers.join_next().await.unwrap().unwrap().unwrap());
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_rotation_reuses_the_shared_client_until_eviction() {
    let (mut tasks, port) = working_cluster().await;
    let refused = RefusedPort::bind().unwrap();
    let working = seeds(port);
    let dead = seeds(refused.address.port());
    let first = Some(working.as_str());
    let last = Some(dead.as_str());
    let config = params(r#"{"host":"127.0.0.1"}"#);
    let wire = wiring();
    let replies = [None, first, first, first, first, first];
    let (before, _initial) = rotation(REDIS_CLUSTER_NODES, &replies);
    let previous = warmed_usage_redis(&config, &wire, &before).await.unwrap();
    assert!(previous.admin.ping(None).await.unwrap());
    let alternate = seeds(redis_node(&mut tasks, Duration::ZERO, Duration::ZERO).await);
    let next = Some(alternate.as_str());
    let (after, rotated) = rotation(
        REDIS_CLUSTER_NODES,
        &[None, next, next, next, first, last, last, first],
    );
    let with_default = params(r#"{"host":"127.0.0.1","socket_timeout":5.0}"#);
    let current = warmed_usage_redis(&with_default, &wire, &after)
        .await
        .unwrap();
    let reads = || rotated.reads.lock().unwrap().clone();
    let key = &current.transport.cache_key;
    assert_eq!(previous.transport.cache_key, *key);
    let cached = &target(&previous).settings.startup_nodes;
    assert_eq!(cached, &target(&current).settings.startup_nodes);
    assert!(current.admin.ping(None).await.unwrap());
    assert_eq!(reads(), [REDIS_CLUSTER_NODES; 4]);

    fill_store(&current.transport, "first", 200).await;
    current.admin.ping(None).await.unwrap_err();
    assert_eq!(reads(), [REDIS_CLUSTER_NODES; 6]);
    fill_store(&current.transport, "second", 200).await;
    concurrent_pings(&current).await;
    current.transport.pubsub_client().await.unwrap();
    assert_eq!(reads(), [REDIS_CLUSTER_NODES; 8]);
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_empty_async_seeds() {
    let (mut tasks, port) = working_cluster().await;
    let first = seeds(port);
    let empty = Some("[]");
    let (secrets, reader) = rotation(
        REDIS_CLUSTER_NODES,
        &[None, Some(&first), Some(&first), empty, empty, empty],
    );
    let direct = RedisFixture::start().await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let direct_port = listener.local_addr().unwrap().port();
    let config = format!(r#"{{"host":"127.0.0.1","port":{direct_port}}}"#);
    let mut bridge = JoinSet::new();
    let status = {
        let forwarding = forward_connections(&listener, &direct, &mut bridge);
        let probe = connection_verdict(&secrets, &config);
        let Either::Left((response, _pending)) = select(pin!(probe), pin!(forwarding)).await else {
            panic!("the direct listener stopped");
        };
        response.status
    };
    assert_eq!(status, "unhealthy");
    assert!(bridge.is_empty());
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        [REDIS_CLUSTER_NODES; 6]
    );
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_url_seeds_sync_cluster() {
    let (mut tasks, port) = working_cluster().await;
    let (secrets, reader) = rotation(
        REDIS_CLUSTER_NODES,
        &[None, Some("[]"), None, None, None, None],
    );
    let config = params(&format!(r#"{{"url":"redis://127.0.0.1:{port}"}}"#));
    let cache = warmed_usage_redis(&config, &wiring(), &secrets)
        .await
        .unwrap();
    assert_eq!(cache.redis_major_version, 8);
    assert_eq!(cache.transport.family, RedisCacheFamily::Standalone);
    assert!(matches!(target(&cache).record, RedisClient::Url(_)));
    assert!(target(&cache).pool.is_some());
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        [REDIS_CLUSTER_NODES; 6]
    );
    let mut workers = JoinSet::new();
    workers.spawn_blocking(move || {
        assert!(cache.admin.sync_ping(None).unwrap());
        // Only a cluster aggregates INFO by node. A direct URL would return a bulk string.
        cache.transport.sync_client.query::<Value>(&cmd("INFO"))
    });
    let reply = workers.join_next().await.unwrap().unwrap().unwrap();
    assert!(matches!(reply, Value::Map(nodes) if nodes.len() == 1));
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_explicit_nodes_recheck() {
    let (mut tasks, port) = working_cluster().await;
    let reader = manager(&[(REDIS_CLUSTER_NODES, "private-invalid-json")]);
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let nodes = seeds(port);
    let bad_timeout = format!(r#"{{"startup_nodes":{nodes},"socket_timeout":-1}}"#);
    let rejected = connection_verdict(&secrets, &bad_timeout).await;
    assert_eq!(rejected.status, "unhealthy");
    assert!(
        !reader
            .reads
            .lock()
            .unwrap()
            .iter()
            .any(|name| name == REDIS_CLUSTER_NODES)
    );
    reader.reads.lock().unwrap().clear();
    let valid = format!(r#"{{"startup_nodes":{nodes}}}"#);
    let response = connection_verdict(&secrets, &valid).await;
    assert_eq!(response.status, "unhealthy");
    let diagnostic = response.error.unwrap();
    assert!(diagnostic.contains(REDIS_CLUSTER_NODES));
    assert!(!diagnostic.contains("private-invalid-json"));
    assert!(reader.reads.lock().unwrap().ends_with(&[
        "REDIS_AZURE_AD_TOKEN".to_owned(),
        REDIS_CLUSTER_NODES.to_owned()
    ]));
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_buffer_rejects_dead_seeds() {
    let refused = RefusedPort::bind().unwrap();
    let nodes = seeds(refused.address.port());
    let reader = manager(&[(REDIS_CLUSTER_NODES, &nodes)]);
    let secrets = live_with_reader(reader, None, Arc::default());
    let wire = wiring();
    assert!(matches!(
        build_from_live_environment(&wire, &secrets).await,
        Err(CoordRedisError::Build(_))
    ));
    let config = settings(r#"{"general_settings":{"use_redis_transaction_buffer":true}}"#);
    assert!(matches!(
        buffer_redis(&config.general_settings, None, &wire, &secrets).await,
        Err(CoordRedisError::Build(_))
    ));
    let caches = RecordingCaches::default();
    let attach = UsageAttach {
        caches: caches.usage(),
        default_redis_ttl: None,
    };
    let probe = RecordingProbe {
        outcome: PingOutcome::Reachable,
    };
    let (cache, logs) = capture_async_logs(init_env_fallback(
        &CoordinationLitellmSettings::default(),
        &wire,
        &secrets,
        &probe,
        &attach,
    ))
    .await;
    assert!(cache.is_none());
    assert!(caches.calls().is_empty());
    assert!(
        messages(&logs, Level::WARN)
            .iter()
            .any(|line| line.contains("could not build"))
    );
}

#[tokio::test]
async fn live_client_read_overrides_a_working_pool() {
    let (mut tasks, port) = working_cluster().await;
    let refused = RefusedPort::bind().unwrap();
    let dead = seeds(refused.address.port());
    let (secrets, reader) = rotation(REDIS_CLUSTER_NODES, &[None, None, None, None, Some(&dead)]);
    let direct = format!(r#"{{"host":"127.0.0.1","port":{port}}}"#);
    let mut wire = wiring();
    let failures = Arc::new(PingFailures::default());
    wire.hooks = Arc::<PingFailures>::clone(&failures);
    let cache = warmed_usage_redis(&params(&direct), &wire, &secrets)
        .await
        .unwrap();
    assert_eq!(failures.0.lock().unwrap()[0].0, "async_ping");
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        [REDIS_CLUSTER_NODES; 5]
    );
    assert!(target(&cache).pool.is_none());
    assert!(matches!(target(&cache).record, RedisClient::Cluster(_)));
    cache.admin.ping(None).await.unwrap_err();
    assert_eq!(failures.0.lock().unwrap().len(), 2);
    assert_eq!(failures.0.lock().unwrap()[1].0, "async_ping");
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_missing_recheck_keeps_sync_nodes_only() {
    let (mut tasks, port) = working_cluster().await;
    let refused = RefusedPort::bind().unwrap();
    let direct = refused.address.port();
    let nodes = seeds(port);
    let (secrets, reader) = rotation(
        REDIS_CLUSTER_NODES,
        &[None, Some(&nodes), None, None, None, None],
    );
    let config = params(&format!(r#"{{"host":"127.0.0.1","port":{direct}}}"#));
    let cache = warmed_usage_redis(&config, &wiring(), &secrets)
        .await
        .unwrap();
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        [REDIS_CLUSTER_NODES; 6]
    );
    assert_eq!(cache.redis_major_version, 8);
    assert!(target(&cache).pool.is_some());
    assert!(matches!(target(&cache).record, RedisClient::Direct(_)));
    cache.admin.ping(None).await.unwrap_err();
    let mut workers = JoinSet::new();
    workers.spawn_blocking(move || cache.admin.sync_ping(None));
    assert!(workers.join_next().await.unwrap().unwrap().unwrap());
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_explicit_nodes_are_preserved_for_the_async_client() {
    let refused = RefusedPort::bind().unwrap();
    let (mut tasks, port) = working_cluster().await;
    let replacement = seeds(port);
    let (secrets, reader) = rotation(REDIS_CLUSTER_NODES, &[Some(&replacement)]);
    let original = seeds(refused.address.port());
    let config = params(&format!(
        r#"{{"startup_nodes":{original},"health_check_interval":11,"socket_keepalive":false,"socket_timeout":1.5,"redis_connect_func":"sync_only","client_name":"async_only","unsupported_option":1}}"#
    ));
    let cache = warmed_usage_redis(&config, &wiring(), &secrets)
        .await
        .unwrap();
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        [REDIS_CLUSTER_NODES]
    );
    assert_eq!(cache.transport.family, RedisCacheFamily::Cluster);
    assert_eq!(cache.redis_major_version, 8);
    let RedisClient::Cluster(record) = &target(&cache).record else {
        panic!("the original nodes select the async cluster");
    };
    assert_eq!(
        record.startup_nodes[0].port,
        i64::from(refused.address.port())
    );
    assert_eq!(record.socket_timeout, Some(1.5_f64));
    assert_eq!(record.health_check_interval, Some(11));
    assert_eq!(record.socket_keepalive, Some(false));
    assert!(record.passthrough.contains_key("client_name"));
    assert!(!record.passthrough.contains_key("redis_connect_func"));
    assert!(!record.passthrough.contains_key("unsupported_option"));
    cache.admin.ping(None).await.unwrap_err();
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_recheck_adds_the_tls_url_to_the_new_seeds() {
    let (secrets, _reader) = rotation(
        REDIS_CLUSTER_NODES,
        &[Some(r#"[{"host":"replacement","port":"6378"}]"#)],
    );
    let env = environment(&[
        (REDIS_CLUSTER_NODES, r#"[{"host":"old","port":6377}]"#),
        (
            "REDIS_URL",
            "rediss://user:secret@alternate:6379/0?username=query&password=other&ssl_check_hostname=yes&ssl_cert_reqs=required&ssl_include_verify_flags=[VERIFY_X509_STRICT,VERIFY_X509_PARTIAL_CHAIN]",
        ),
    ]);
    let mut connection =
        resolve_redis_kwargs(RedisOverrides::default(), ClientKind::Sync, &env).unwrap();
    recheck_cluster(&mut connection, &secrets).await.unwrap();
    let nodes = connection.startup_nodes.unwrap();
    assert_eq!(nodes.len(), 2);
    assert_eq!(nodes[0].host, "replacement");
    assert_eq!(nodes[0].port, 6378);
    assert_eq!(nodes[1].host, "alternate");
    assert_eq!(nodes[1].port, 6379);
    assert_eq!(connection.ssl, Some(true));
    assert_eq!(
        connection.passthrough["ssl_check_hostname"],
        PassthroughValue::Bool(true)
    );
    assert_eq!(
        connection.passthrough["ssl_cert_reqs"],
        PassthroughValue::Text("required".to_owned())
    );
    assert_eq!(connection.username.as_deref(), Some("user"));
    assert_eq!(connection.password.unwrap().expose_secret(), "secret");
}

#[rstest]
#[case::nonzero_database(Some("redis://127.0.0.1:6379/1"))]
#[case::nonzero_query_database(Some("redis://127.0.0.1:6379/0?db=1"))]
#[case::unix(Some("redis+unix:///unused.sock"))]
#[case::unix_without_cluster_support(Some("unix:///unused.sock"))]
#[case::direct_only(None)]
#[tokio::test]
async fn live_empty_recheck_requires_a_cluster_url(#[case] url: Option<&str>) {
    let (secrets, _reader) = rotation(REDIS_CLUSTER_NODES, &[Some("[]")]);
    let mut env = environment(&[
        (REDIS_CLUSTER_NODES, r#"[{"host":"old","port":6378}]"#),
        ("REDIS_HOST", "direct"),
    ]);
    if let Some(address) = url {
        env.insert("REDIS_URL".to_owned(), address.to_owned());
    }
    let mut connection =
        resolve_redis_kwargs(RedisOverrides::default(), ClientKind::Sync, &env).unwrap();
    let error = recheck_cluster(&mut connection, &secrets)
        .await
        .unwrap_err();
    assert!(matches!(error, CoordRedisError::MissingTarget));
}

#[tokio::test]
async fn live_cluster_pool_validation_precedes_async_client_reads() {
    let (mut tasks, port) = working_cluster().await;
    let nodes = seeds(port);
    let (secrets, reader) = rotation(
        REDIS_CLUSTER_NODES,
        &[None, Some(&nodes), None, Some("bad-seeds")],
    );
    let failure = connection_verdict(&secrets, r#"{"host":"127.0.0.1"}"#).await;
    assert_eq!(failure.status, "unhealthy");
    assert!(failure.error.unwrap().contains(REDIS_CLUSTER_NODES));
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        [REDIS_CLUSTER_NODES; 4]
    );
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_single_use_seed_keeps_the_discovered_sync_owner() {
    let (mut tasks, port) = working_cluster().await;
    let (bootstrap, owner) = single_use_seed(&mut tasks).await;
    let seed = seeds(bootstrap.local_addr().unwrap().port());
    let active = seeds(port);
    let last = Some(active.as_str());
    let (secrets, reader) = rotation(
        REDIS_CLUSTER_NODES,
        &[None, Some(&seed), None, last, last, last],
    );
    let mut wire = wiring();
    let failures = Arc::new(PingFailures::default());
    wire.hooks = Arc::<PingFailures>::clone(&failures);
    let config = params(r#"{"host":"127.0.0.1"}"#);
    let cache = warmed_usage_redis(&config, &wire, &secrets).await.unwrap();
    assert_eq!(cache.redis_major_version, 8);
    assert!(failures.0.lock().unwrap().is_empty());
    assert!(cache.admin.ping(Some("explicit")).await.unwrap());
    assert_eq!(failures.1.lock().unwrap().as_deref(), Some("explicit"));
    let before = owner.load(Ordering::SeqCst);
    let mut workers = JoinSet::new();
    workers.spawn_blocking(move || cache.admin.sync_ping(None));
    assert!(workers.join_next().await.unwrap().unwrap().unwrap());
    assert!(owner.load(Ordering::SeqCst) > before);
    assert!(bootstrap.accept().now_or_never().is_none());
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        [REDIS_CLUSTER_NODES; 6]
    );
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_rotated_cluster_survives_a_rejected_sync_ping() {
    let (mut tasks, port) = working_cluster().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let direct = listener.local_addr().unwrap().port();
    let mut server = JoinSet::new();
    server.spawn(async move {
        let mut info = await_command(&listener, "INFO").await;
        info.send(b"+redis_version:7.0.0\r\n".to_vec())
            .await
            .unwrap();
        let mut sync = await_command(&listener, "PING").await;
        sync.send(b"-ERR denied\r\n".to_vec()).await.unwrap();
    });
    let active = seeds(port);
    let (secrets, _reader) = rotation(
        REDIS_CLUSTER_NODES,
        &[None, None, None, None, Some(&active)],
    );
    let mut wire = wiring();
    let failures = Arc::new(PingFailures::default());
    wire.hooks = Arc::<PingFailures>::clone(&failures);
    let config = params(&format!(r#"{{"host":"127.0.0.1","port":{direct}}}"#));
    let cache = warmed_usage_redis(&config, &wire, &secrets).await.unwrap();
    timeout(Duration::from_secs(2), server.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(cache.redis_major_version, 7);
    assert_eq!(
        failures.0.lock().unwrap().as_slice(),
        [(
            "redis_sync_ping",
            "Redis startup connection failed".to_owned()
        )]
    );
    assert!(cache.admin.ping(None).await.unwrap());
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_explicit_empty_nodes_allow_the_environment_url() {
    let (mut tasks, port) = working_cluster().await;
    let url = format!("redis://127.0.0.1:{port}");
    let reader = manager(&[("REDIS_URL", &url)]);
    let secrets = live_with_reader(reader, None, Arc::default());
    let cache = warmed_usage_redis(&params(r#"{"startup_nodes":[]}"#), &wiring(), &secrets)
        .await
        .unwrap();
    assert_eq!(cache.transport.family, RedisCacheFamily::Standalone);
    assert!(matches!(target(&cache).record, RedisClient::Url(_)));
    assert!(cache.admin.ping(None).await.unwrap());
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_selected_cluster_must_discover_the_replacement() {
    let (mut tasks, port) = working_cluster().await;
    let refused = RefusedPort::bind().unwrap();
    let selected = seeds(port);
    let replacement = seeds(refused.address.port());
    let (secrets, reader) = rotation(REDIS_CLUSTER_NODES, &[Some(&selected), Some(&replacement)]);
    let config = params(r#"{"host":"127.0.0.1"}"#);
    assert!(matches!(
        warmed_usage_redis(&config, &wiring(), &secrets).await,
        Err(CoordRedisError::Build(_))
    ));
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        [REDIS_CLUSTER_NODES; 2]
    );
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_direct_ping_uses_the_fresh_pool_port() {
    let (mut tasks, sync) = working_cluster().await;
    let constructor = redis_node(&mut tasks, Duration::ZERO, Duration::ZERO).await;
    let fresh = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = fresh.local_addr().unwrap().port();
    let client = redis_node(&mut tasks, Duration::ZERO, Duration::ZERO).await;
    let ports = [sync, constructor, port, client].map(|value| value.to_string());
    let replies = ports.each_ref().map(|value| Some(value.as_str()));
    let (secrets, reader) = rotation("REDIS_PORT", &replies);
    let config = params(r#"{"host":"127.0.0.1"}"#);
    let wire = wiring();
    let answer = async {
        let mut connection = await_command(&fresh, "PING").await;
        connection.send(b"+PONG\r\n".to_vec()).await.unwrap();
    };
    let build = warmed_usage_redis(&config, &wire, &secrets);
    let (result, ()) = timeout(Duration::from_secs(3), join(build, answer))
        .await
        .unwrap();
    let cache = result.unwrap();
    assert_eq!(reader.reads.lock().unwrap().as_slice(), ["REDIS_PORT"; 4]);
    assert_eq!(target(&cache).settings.port, Some(i64::from(port)));
    assert!(target(&cache).pool.is_some());
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_cluster_url_query_overrides_path_and_socket_options() {
    let (secrets, _reader) = rotation(REDIS_CLUSTER_NODES, &[Some("[]")]);
    let env = environment(&[
        (REDIS_CLUSTER_NODES, "[]"),
        (
            "REDIS_URL",
            "redis://alternate:6390/1?db=0&socket_timeout=&socket_timeout=0.25&socket_timeout=7&socket_connect_timeout=1.5&socket_keepalive=N&health_check_interval=27&max_connections=44&username=tester&password=a%2520b",
        ),
        ("REDIS_SOCKET_TIMEOUT", "3"),
        ("REDIS_SOCKET_CONNECT_TIMEOUT", "4"),
    ]);
    let mut connection =
        resolve_redis_kwargs(RedisOverrides::default(), ClientKind::Sync, &env).unwrap();
    recheck_cluster(&mut connection, &secrets).await.unwrap();
    assert_eq!(connection.startup_nodes.unwrap()[0].port, 6390);
    assert_eq!(connection.username.as_deref(), Some("tester"));
    assert_eq!(connection.password.unwrap().expose_secret(), "a%20b");
    assert_eq!(connection.socket_timeout, Some(0.25_f64));
    assert_eq!(connection.socket_connect_timeout, Some(1.5_f64));
    assert_eq!(connection.socket_keepalive, Some(false));
    assert_eq!(connection.health_check_interval, Some(27));
    assert_eq!(connection.max_connections, Some(44));
}

#[rstest]
#[case::scheme("invalid-url")]
#[case::driver_only_scheme("redis+unix:///socket")]
#[case::blank_number("redis://127.0.0.1?socket_timeout=%20")]
#[case::read_size("redis://127.0.0.1?socket_read_size=invalid")]
#[case::timeout("redis://127.0.0.1?timeout=invalid")]
#[case::tls("redis://127.0.0.1?ssl_min_version=invalid")]
#[case::protocol("redis://127.0.0.1?protocol=resp2")]
#[case::flags("redis://127.0.0.1?ssl_include_verify_flags=invalid")]
#[case::exclude_flags("redis://127.0.0.1?ssl_exclude_verify_flags=invalid")]
#[case::mixed_flags("rediss://127.0.0.1?ssl_include_verify_flags=[VERIFY_X509_STRICT,%20invalid]")]
#[tokio::test]
async fn live_invalid_constructor_pool_url_stops_further_reads(#[case] invalid: &str) {
    let (mut tasks, port) = working_cluster().await;
    let address = format!("redis://127.0.0.1:{port}");
    let good = Some(address.as_str());
    let name = "POOL_URL";
    let (secrets, reader) = rotation(name, &[good, Some(invalid), good, good]);
    secrets
        .environment
        .lock()
        .await
        .insert("REDIS_URL".to_owned(), "os.environ/POOL_URL".to_owned());
    let error = build_from_live_environment(&wiring(), &secrets)
        .await
        .err()
        .expect("the constructor must parse its own pool URL");
    assert_eq!(reader.reads.lock().unwrap().as_slice(), [name; 2]);
    assert!(!error.to_string().contains(invalid));
    tasks.shutdown().await;
}

#[rstest]
#[case::repeated_empty_slots(false)]
#[case::stalled_reconnect(true)]
#[tokio::test]
async fn live_buffer_rejects_empty_cluster_slots(#[case] stall: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let seed = seeds(listener.local_addr().unwrap().port());
    let nodes = Some(seed.as_str());
    let (secrets, reader) = rotation(REDIS_CLUSTER_NODES, &[nodes, None, nodes, nodes, nodes]);
    if stall {
        *secrets.environment.lock().await = environment(&[
            ("REDIS_SOCKET_TIMEOUT", "0.2"),
            ("REDIS_SOCKET_CONNECT_TIMEOUT", "1"),
        ]);
    }
    let config = settings(r#"{"general_settings":{"use_redis_transaction_buffer":true}}"#);
    let wire = wiring();
    let mut retries = JoinSet::new();
    let answer = async {
        if stall {
            answer_slots(&listener, "*0\r\n").await;
            // Keep the port open so reconnects stall instead of getting a refusal.
            Some(listener)
        } else {
            repeat_slots(listener, "*0\r\n".to_owned(), &mut retries).await;
            None
        }
    };
    let build = buffer_redis(&config.general_settings, None, &wire, &secrets);
    let (result, _held) = timeout(Duration::from_secs(3), join(build, answer))
        .await
        .unwrap();
    retries.shutdown().await;
    assert!(matches!(result, Err(CoordRedisError::Build(_))));
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        [REDIS_CLUSTER_NODES; 4]
    );
}

#[tokio::test]
async fn live_manager_only_empty_nodes_survive_until_the_sync_recheck() {
    let (mut tasks, port) = working_cluster().await;
    let active = seeds(port);
    let node = Some(active.as_str());
    let empty = Some("[]");
    let (secrets, reader) = rotation(
        REDIS_CLUSTER_NODES,
        &[empty, None, empty, node, empty, empty, node],
    );
    let cache = build_from_live_environment(&wiring(), &secrets)
        .await
        .unwrap()
        .unwrap();
    assert!(cache.admin.ping(None).await.unwrap());
    assert_eq!(cache.transport.family, RedisCacheFamily::Standalone);
    assert!(target(&cache).pool.is_none());
    assert_eq!(cache.redis_major_version, 8);
    assert!(cache.admin.ping(None).await.unwrap());
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        [REDIS_CLUSTER_NODES; 7]
    );
    let mut workers = JoinSet::new();
    workers.spawn_blocking(move || cache.admin.sync_ping(None));
    assert!(workers.join_next().await.unwrap().unwrap().unwrap());
    tasks.shutdown().await;
}

#[test]
fn live_ordinary_resolver_still_requires_a_target_for_empty_seeds() {
    let env = environment(&[(REDIS_CLUSTER_NODES, "[]")]);
    let result = resolve_redis_kwargs(RedisOverrides::default(), ClientKind::Async, &env);
    assert!(matches!(result, Err(RedisSettingsError::MissingTarget)));
}

#[rstest]
#[case::pool(false, "private-invalid-json")]
#[case::client(true, "private-invalid-json")]
#[case::empty_client(true, "[]")]
#[tokio::test]
async fn live_buffer_survives_bad_async_nodes_and_retries_initialization(
    #[case] client: bool,
    #[case] invalid: &str,
) {
    let (mut tasks, port) = working_cluster().await;
    let active = seeds(port);
    let node = Some(active.as_str());
    let mut replies = vec![node, None, node, node, node];
    if client {
        replies.push(node);
    }
    replies.push(Some(invalid));
    let reads = replies.len();
    replies.extend([node, node]);
    let (secrets, reader) = rotation(REDIS_CLUSTER_NODES, &replies);
    let config = settings(r#"{"general_settings":{"use_redis_transaction_buffer":true}}"#);
    let mut wire = wiring();
    let failures = Arc::new(PingFailures::default());
    wire.hooks = Arc::<PingFailures>::clone(&failures);
    let cache = buffer_redis(&config.general_settings, None, &wire, &secrets)
        .await
        .unwrap()
        .unwrap();
    cache.admin.ping(None).await.unwrap_err();
    assert_eq!(reader.reads.lock().unwrap().len(), reads);
    assert_eq!(cache.redis_major_version, 8);
    assert!(failures.0.lock().unwrap().is_empty());
    assert!(cache.admin.ping(None).await.unwrap());
    assert_eq!(reader.reads.lock().unwrap().len(), replies.len());
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_distinct_constructor_arguments_do_not_share_a_rotated_client() {
    let (mut tasks, port) = working_cluster().await;
    let nodes = seeds(port);
    let first = Some(nodes.as_str());
    let (secrets, reader) = rotation(
        REDIS_CLUSTER_NODES,
        &[
            None, first, first, first, first, first, None, first, first, first, first, first,
        ],
    );
    let wire = wiring();
    let explicit = params(r#"{"host":"127.0.0.1","password":"one-secret"}"#);
    let changed = params(r#"{"host":"127.0.0.1","password":"another-secret"}"#);
    let old = warmed_usage_redis(&explicit, &wire, &secrets)
        .await
        .unwrap();
    let new = warmed_usage_redis(&changed, &wire, &secrets).await.unwrap();
    assert_ne!(old.transport.cache_key, new.transport.cache_key);
    assert!(!old.transport.cache_key.contains("one-secret"));
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        [REDIS_CLUSTER_NODES; 12]
    );
    tasks.shutdown().await;
}

#[rstest]
#[case::database(r#""db":1"#)]
#[case::socket(r#""path":"/redis.sock""#)]
#[tokio::test]
async fn live_async_cluster_validation_does_not_abort_sync_construction(#[case] invalid: &str) {
    let (mut tasks, port) = working_cluster().await;
    let active = seeds(port);
    let config = params(&format!(r#"{{"startup_nodes":{active},{invalid}}}"#));
    let secrets = live_with_reader(manager(&[]), None, Arc::default());
    let mut wire = wiring();
    let failures = Arc::new(PingFailures::default());
    wire.hooks = Arc::<PingFailures>::clone(&failures);
    let cache = warmed_usage_redis(&config, &wire, &secrets).await.unwrap();
    assert_eq!(cache.redis_major_version, 8);
    assert!(failures.0.lock().unwrap().is_empty());
    let error = cache.admin.ping(None).await.unwrap_err();
    assert!(error.to_string().contains("async client settings"));
    assert!(failures.0.lock().unwrap().is_empty());
    let mut workers = JoinSet::new();
    workers.spawn_blocking(move || cache.admin.sync_ping(None));
    assert!(workers.join_next().await.unwrap().unwrap().unwrap());
    tasks.shutdown().await;
}

#[test]
fn live_coordination_without_any_target_still_fails() {
    let env = environment(&[]);
    let mode = ClientMode::Coordination(ClientKind::Async);
    let result = resolve_redis_kwargs(RedisOverrides::default(), mode, &env);
    assert!(matches!(result, Err(RedisSettingsError::MissingTarget)));
}

#[tokio::test]
async fn live_invalid_sync_url_stops_before_constructor_pool() {
    let name = "CACHE_URL";
    let (secrets, reader) = rotation(name, &[Some("bad-url"), Some("redis://127.0.0.1:6379")]);
    secrets
        .environment
        .lock()
        .await
        .insert("REDIS_URL".to_owned(), "os.environ/CACHE_URL".to_owned());
    let result = build_from_live_environment(&wiring(), &secrets).await;
    assert!(matches!(result, Err(CoordRedisError::MissingTarget)));
    assert_eq!(reader.reads.lock().unwrap().as_slice(), [name]);
}

async fn concurrent_pings(cache: &RedisCache) {
    let (first, second) = join(cache.admin.ping(None), cache.admin.ping(None)).await;
    assert!(first.unwrap());
    assert!(second.unwrap());
}

async fn answer_held_ping(held: &mut Framed<TcpStream, ValueCodec>) {
    let frame = held.next().await.unwrap().unwrap();
    assert_eq!(from_redis_value::<Vec<String>>(frame).unwrap(), ["PING"]);
    held.send(b"+PONG\r\n".to_vec()).await.unwrap();
}

async fn rotating_pool() -> (JoinSet<()>, TcpListener, LiveSecrets, Arc<Rotation>) {
    let (tasks, port) = working_cluster().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let live = port.to_string();
    let fresh = listener.local_addr().unwrap().port().to_string();
    let normal = Some(live.as_str());
    let replies = [normal, normal, Some(fresh.as_str()), normal, normal, normal];
    let (secrets, reader) = rotation("REDIS_PORT", &replies);
    (tasks, listener, secrets, reader)
}

#[tokio::test]
async fn live_warm_cache_pings_the_held_socket_without_reconnecting() {
    let (mut tasks, listener, secrets, reader) = rotating_pool().await;
    let wire = wiring();
    let config = params(r#"{"host":"127.0.0.1"}"#);
    let build = async {
        let first = warmed_usage_redis(&config, &wire, &secrets).await.unwrap();
        assert!(first.admin.ping(None).await.unwrap());
        let next = warmed_usage_redis(&config, &wire, &secrets).await.unwrap();
        assert!(next.admin.ping(None).await.unwrap());
    };
    let serve = async {
        let mut held = await_command(&listener, "PING").await;
        held.send(b"+PONG\r\n".to_vec()).await.unwrap();
        answer_held_ping(&mut held).await;
        answer_held_ping(&mut held).await;
        answer_held_ping(&mut held).await;
    };
    timeout(Duration::from_secs(3), join(build, serve))
        .await
        .unwrap();
    assert!(listener.accept().now_or_never().is_none());
    assert_eq!(reader.reads.lock().unwrap().as_slice(), ["REDIS_PORT"; 6]);
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_empty_nodes_with_a_host_keep_cluster_options() {
    let (mut tasks, port) = working_cluster().await;
    let active = seeds(port);
    let node = Some(active.as_str());
    let empty = Some("[]");
    let (secrets, reader) = rotation(
        REDIS_CLUSTER_NODES,
        &[None, empty, node, empty, empty, node],
    );
    let config = params(r#"{"host":"127.0.0.1","reinitialize_steps":7}"#);
    let cache = warmed_usage_redis(&config, &wiring(), &secrets)
        .await
        .unwrap();
    assert_eq!(cache.redis_major_version, 8);
    assert!(
        cache
            .transport
            .settings
            .passthrough
            .contains_key("reinitialize_steps")
    );
    assert!(cache.admin.ping(None).await.unwrap());
    assert_eq!(reader.reads.lock().unwrap().len(), 6);
    tasks.shutdown().await;
}

#[rstest]
#[case::query("redis://", "?password=test%2520only")]
#[case::userinfo("redis://:test%2520only@", "?password=other")]
#[tokio::test]
async fn live_url_password_authenticates_once_decoded(#[case] prefix: &str, #[case] query: &str) {
    let fixture = password_only_redis("test%20only").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = params(&format!(r#"{{"url":"{prefix}127.0.0.1:{port}{query}"}}"#));
    let secrets = live_with_reader(manager(&[]), None, Arc::default());
    let check = async {
        let cache = warmed_usage_redis(&config, &wiring(), &secrets)
            .await
            .unwrap();
        assert!(cache.admin.ping(None).await.unwrap());
        let mut workers = JoinSet::new();
        workers.spawn_blocking(move || cache.admin.sync_ping(None));
        workers.join_next().await.unwrap().unwrap().unwrap()
    };
    let mut bridge = JoinSet::new();
    let forwarding = forward_connections(&listener, &fixture, &mut bridge);
    let Either::Left((authenticated, _pending)) = select(pin!(check), pin!(forwarding)).await
    else {
        panic!("authentication listener stopped");
    };
    assert!(authenticated);
}

#[tokio::test]
async fn live_failed_initialization_preserves_the_oldest_client() {
    let (mut tasks, port) = working_cluster().await;
    let config = params(&format!(r#"{{"host":"127.0.0.1","port":{port}}}"#));
    let wire = wiring();
    let secrets = live_with_reader(manager(&[]), None, Arc::default());
    let first = warmed_usage_redis(&config, &wire, &secrets).await.unwrap();
    assert!(first.admin.ping(None).await.unwrap());
    fill_store(&first.transport, "other", 199).await;
    let other = params(&format!(
        r#"{{"host":"127.0.0.1","port":{port},"socket_timeout":2}}"#
    ));
    let replies = [None, None, None, Some("bad-json")];
    let (bad, failed) = rotation(REDIS_CLUSTER_NODES, &replies);
    let broken = warmed_usage_redis(&other, &wire, &bad).await.unwrap();
    assert_ne!(broken.transport.cache_key, first.transport.cache_key);
    assert_eq!(failed.reads.lock().unwrap().len(), 4);
    let (again, reader) = rotation(REDIS_CLUSTER_NODES, &replies);
    let hit = warmed_usage_redis(&config, &wire, &again).await.unwrap();
    assert_eq!(reader.reads.lock().unwrap().len(), 3);
    assert!(hit.admin.ping(None).await.unwrap());
    tasks.shutdown().await;
}
