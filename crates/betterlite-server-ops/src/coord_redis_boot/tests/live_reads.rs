#![cfg(test)]

use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use betterlite_redis::redis_cache::error::RedisCacheError;
use betterlite_redis::redis_cache_admin::info_parse::InfoValue;
use betterlite_redis::redis_client_reuse::error::ClientReuseError;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::model::settings::ClientKind;
use betterlite_redis::redis_connection_settings::resolve::resolve_redis_kwargs;
use betterlite_redis::redis_connection_settings::secret_reads::{
    ENVIRONMENT_KWARGS, read_through_manager,
};
use betterlite_redis::redis_live_client::LiveClientError;
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_types::KeyManagementSystem;
use betterlite_server_management::proxy_request_contracts::coordination_redis::BoolOrText;
use betterlite_test_ports::refused_port::RefusedPort;
use futures_util::future::{Either, join, select};
use futures_util::{SinkExt as _, StreamExt as _};
use redis::{ValueCodec, from_redis_value};
use rstest::rstest;
use secrecy::ExposeSecret as _;
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::runtime::Builder;
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, timeout};
use tokio_util::codec::Framed;
use tracing::Level;

use super::support::{
    PingOutcome, RecordingCaches, RecordingProbe, block, capture_async_logs, environment, params,
    settings, wiring,
};
use crate::coord_redis_boot::attach::UsageAttach;
use crate::coord_redis_boot::build::{
    build_from_live_environment, build_usage_redis, client_environment, fallback_request,
    inferred_request, usage_reads,
};
use crate::coord_redis_boot::env_refs::ReferenceRead;
use crate::coord_redis_boot::error::CoordRedisError;
use crate::coord_redis_boot::init::{
    AdminPing, buffer_redis, init_env_fallback, init_from_config, init_from_db,
};
use crate::coord_redis_boot::settings::CoordinationLitellmSettings;
use crate::coordination_redis_routes::probe::{DisposableRedisFactory as _, UsageRedisProbe};
use crate::redis_cache_wiring::build::RedisCacheWiringError;

fn manager(pairs: &[(&str, &str)]) -> Arc<RecordingReader> {
    let reader = Arc::new(RecordingReader::default());
    *reader.answers.lock().unwrap() = environment(pairs);
    reader
}

fn hosted_host(port: u16) -> LiveSecrets {
    let env = environment(&[("REDIS_PORT", &port.to_string())]);
    live_with_reader(
        manager(&[("REDIS_HOST", "127.0.0.1")]),
        Some(vec!["REDIS_HOST".to_owned()]),
        Arc::new(Mutex::new(env)),
    )
}

#[tokio::test]
async fn live_config_reads_the_manager_password() {
    let reader = manager(&[("COORD_PASSWORD", "remote-only")]);
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let config = block(r#"{"host":"cache", "password":"os.environ/COORD_PASSWORD"}"#);
    let resolved = config
        .resolve_params(&secrets, ReferenceRead::Secret)
        .await
        .unwrap();
    assert_eq!(resolved.password.unwrap().expose_secret(), "remote-only");
    assert_eq!(reader.reads.lock().unwrap().as_slice(), ["COORD_PASSWORD"]);
}

#[tokio::test]
async fn live_config_rejects_a_boolean_password_and_accepts_ssl() {
    let reader = manager(&[("COORD_PASSWORD", "True"), ("FLAG", "true")]);
    let secrets = live_with_reader(reader, None, Arc::default());
    let config = block(r#"{"host":"cache", "password":"os.environ/COORD_PASSWORD"}"#);
    let error = config
        .resolve_params(&secrets, ReferenceRead::Secret)
        .await
        .unwrap_err();
    assert!(matches!(error, CoordRedisError::Params(_)));
    assert!(error.to_string().contains("password"));
    assert!(!error.to_string().to_lowercase().contains("true"));
    let flags = block(r#"{"ssl":"os.environ/FLAG","aws_iam_auth":"os.environ/COORD_PASSWORD"}"#);
    let resolved = flags
        .resolve_params(&secrets, ReferenceRead::Secret)
        .await
        .unwrap();
    assert_eq!(resolved.ssl, Some(true));
    assert_eq!(resolved.aws_iam_auth, Some(BoolOrText::Bool(true)));
}

#[tokio::test]
async fn live_config_attaches_a_manager_host_and_password() {
    let config = settings(
        r#"{"general_settings":{"coordination_redis":{"host":"os.environ/CACHE","port":6379}}}"#,
    );
    let reader = manager(&[("CACHE", "127.0.0.1"), ("REDIS_PASSWORD", "true")]);
    let secrets = live_with_reader(reader, None, Arc::default());
    let caches = RecordingCaches::default();
    let attach = UsageAttach {
        caches: caches.usage(),
        default_redis_ttl: None,
    };
    let redis = init_from_config(&config, &secrets, &wiring(), &attach)
        .await
        .unwrap()
        .unwrap();
    let connection = &redis.transport.settings;
    assert_eq!(connection.host.as_deref(), Some("127.0.0.1"));
    assert_eq!(
        connection.password.as_ref().unwrap().expose_secret(),
        "true"
    );
    assert!(Arc::ptr_eq(&redis, &caches.spend.caches()[0]));
}

#[tokio::test]
async fn live_usage_reads_eager_and_reached_lazy_names_in_order() {
    let reader = manager(&[("REDIS_PASSWORD", "manager-only")]);
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let config = params(r#"{"host":"cache","port":6380}"#);
    let (copy, family) = usage_reads(&config, &secrets).await.unwrap();
    assert_eq!(family, RedisCacheFamily::Standalone);
    assert_eq!(copy["REDIS_PASSWORD"], "manager-only");
    let mut expected = vec!["REDIS_CLUSTER_NODES".to_owned()];
    expected.extend(ENVIRONMENT_KWARGS.map(|kwarg| format!("REDIS_{}", kwarg.to_uppercase())));
    expected.extend(
        [
            "REDIS_CLUSTER_NODES",
            "REDIS_SENTINEL_NODES",
            "REDIS_SENTINEL_PASSWORD",
            "REDIS_SERVICE_NAME",
            "REDIS_AZURE_AD_TOKEN",
        ]
        .map(str::to_owned),
    );
    assert_eq!(*reader.reads.lock().unwrap(), expected);
}

#[tokio::test]
async fn live_usage_reads_explicit_nodes_and_skips_overridden_names() {
    let reader = manager(&[]);
    let env = environment(&[("REDIS_CLUSTER_NODES", "stale")]);
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::new(Mutex::new(env)));
    let config = params(
        r#"{"startup_nodes":[{"host":"cache","port":6380}],"service_name":"main","sentinel_password":"explicit"}"#,
    );
    let (copy, family) = usage_reads(&config, &secrets).await.unwrap();
    assert_eq!(family, RedisCacheFamily::Cluster);
    assert!(!copy.contains_key("REDIS_CLUSTER_NODES"));
    let mut expected = ENVIRONMENT_KWARGS
        .map(|kwarg| format!("REDIS_{}", kwarg.to_uppercase()))
        .to_vec();
    expected.extend(["REDIS_SENTINEL_NODES", "REDIS_AZURE_AD_TOKEN"].map(str::to_owned));
    assert_eq!(*reader.reads.lock().unwrap(), expected);
}

#[tokio::test]
async fn live_fallback_does_not_restore_missing_numeric_references_during_replay() {
    let reader = manager(&[]);
    let env = environment(&[
        ("REDIS_HOST", "127.0.0.1"),
        ("REDIS_PORT", "os.environ/UNSET_PORT"),
    ]);
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec!["UNSET_PORT".to_owned()]),
        Arc::new(Mutex::new(env)),
    );
    let (request, client) = fallback_request(&secrets).await.unwrap();
    assert!(!client.contains_key("REDIS_PORT"));
    assert_eq!(request.family, RedisCacheFamily::Standalone);
    assert_eq!(reader.reads.lock().unwrap().as_slice(), ["UNSET_PORT"]);
}

#[tokio::test]
async fn live_usage_invalid_sentinel_stops_later_secret_reads() {
    let reader = manager(&[("REDIS_SENTINEL_NODES", "bad-json")]);
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let config = params(r#"{"startup_nodes":[{"host":"cache","port":6379}]}"#);
    let failure = usage_reads(&config, &secrets).await.unwrap_err();
    assert_eq!(
        failure.client_diagnostic(),
        "REDIS_SENTINEL_NODES must be a JSON array of Sentinel nodes"
    );
    let mut expected = ENVIRONMENT_KWARGS
        .map(|kwarg| format!("REDIS_{}", kwarg.to_uppercase()))
        .to_vec();
    expected.push("REDIS_SENTINEL_NODES".to_owned());
    assert_eq!(*reader.reads.lock().unwrap(), expected);
}

#[tokio::test]
async fn live_usage_empty_startup_nodes_skip_the_family_lookup() {
    let nodes = r#"[{"host":"cluster.test","port":6379}]"#;
    let reader = manager(&[("REDIS_CLUSTER_NODES", nodes)]);
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec!["REDIS_CLUSTER_NODES".to_owned()]),
        Arc::default(),
    );
    let config = params(r#"{"host":"cache","startup_nodes":[]}"#);
    let (copy, family) = usage_reads(&config, &secrets).await.unwrap();
    assert_eq!(family, RedisCacheFamily::Standalone);
    assert_eq!(copy["REDIS_CLUSTER_NODES"], nodes);
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        ["REDIS_CLUSTER_NODES"]
    );
}

#[tokio::test]
async fn live_usage_stops_at_malformed_cluster_nodes() {
    let reader = manager(&[("REDIS_CLUSTER_NODES", "broken")]);
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let config = params(r#"{"host":"cache"}"#);
    let error = usage_reads(&config, &secrets).await.unwrap_err();
    assert!(matches!(error, CoordRedisError::ClusterNodes { .. }));
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        ["REDIS_CLUSTER_NODES"]
    );
}

#[tokio::test]
async fn live_usage_preserves_the_override_error_before_lazy_client_reads() {
    let reader = manager(&[]);
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let config = params(r#"{"host":"cache", "socket_timeout":[]}"#);
    let error = usage_reads(&config, &secrets).await.unwrap_err();
    assert!(matches!(error, CoordRedisError::Overrides { .. }));
    assert_eq!(
        error.client_diagnostic(),
        "the coordination Redis client settings are invalid"
    );
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        ["REDIS_CLUSTER_NODES"]
    );
}

#[tokio::test]
async fn live_sentinel_password_survives_an_overridden_invalid_timeout() {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let config = params(&format!(
        r#"{{"sentinel_nodes":[["127.0.0.1",{port}]],"service_name":"main"}}"#
    ));
    let reader = manager(&[("REDIS_SENTINEL_PASSWORD", "current")]);
    let env = environment(&[
        ("REDIS_SENTINEL_PASSWORD", "stale"),
        ("REDIS_SOCKET_TIMEOUT", "invalid"),
    ]);
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec!["REDIS_SENTINEL_PASSWORD".to_owned()]),
        Arc::new(Mutex::new(env)),
    );
    let cache = build_usage_redis(&config, &wiring(), &secrets)
        .await
        .unwrap();
    let settings = &cache.transport.settings;
    assert_eq!(settings.socket_timeout, Some(5.0_f64));
    assert_eq!(
        settings.sentinel_password.as_ref().unwrap().expose_secret(),
        "current"
    );
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        ["REDIS_SENTINEL_PASSWORD"]
    );
}

#[tokio::test]
async fn live_usage_reports_the_final_resolution_failure() {
    let reader = manager(&[("REDIS_PORT", "invalid")]);
    let secrets = live_with_reader(reader, None, Arc::default());
    let error = usage_reads(&params(r#"{"host":"cache"}"#), &secrets)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("REDIS_PORT"));
}

#[tokio::test]
async fn live_usage_copy_keeps_the_manager_selected_cluster_nodes() {
    let name = "REDIS_CLUSTER_NODES";
    let nodes = r#"[{"host":"selected","port":6380}]"#;
    let reader = manager(&[(name, nodes)]);
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec![name.to_owned()]),
        Arc::new(Mutex::new(environment(&[(name, "stale")]))),
    );
    let config = params(r#"{"host":"cache"}"#);
    let (copy, family) = usage_reads(&config, &secrets).await.unwrap();
    assert_eq!(family, RedisCacheFamily::Cluster);
    assert_eq!(copy[name], nodes);
    assert_eq!(reader.reads.lock().unwrap().as_slice(), [name]);
}

async fn assert_build_deadline<F, T>(listener: TcpListener, handshake: &str, build: F)
where
    F: Future<Output = Result<T, CoordRedisError>>,
{
    let seed = async {
        let (socket, _peer) = listener.accept().await.unwrap();
        let mut connection = Framed::new(socket, ValueCodec::default());
        loop {
            let command = connection.next().await.unwrap().unwrap();
            let args = from_redis_value::<Vec<String>>(command).unwrap();
            if args[0] == handshake {
                break;
            }
            assert_eq!(args[0], "CLIENT");
            connection.send(b"+OK\r\n".to_vec()).await.unwrap();
        }
        let mut workers = JoinSet::new();
        workers.spawn_blocking(|| {});
        timeout(Duration::from_millis(300), workers.join_next())
            .await
            .expect("the handshake must leave the blocking worker free")
            .unwrap()
            .unwrap();
        assert!(
            connection.next().await.is_none(),
            "the client must close the seed socket"
        );
    };
    let start = Instant::now();
    let (result, ()) = timeout(Duration::from_millis(800), join(build, seed))
        .await
        .expect("the handshake must release the socket and blocking pool within both timeouts");
    assert!(start.elapsed() >= Duration::from_millis(500));
    assert!(matches!(
        result,
        Err(CoordRedisError::Build(RedisCacheWiringError::Connect(
            RedisCacheError::ClientReuse(ClientReuseError::Live(LiveClientError::Redis(_)))
        )))
    ));
}

#[rstest]
#[case::ping(false, "PING")]
#[case::readonly(true, "READONLY")]
fn live_cluster_build_times_out_when_the_first_ping_goes_unanswered(
    #[case] replicas: bool,
    #[case] handshake: &str,
) {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let config = params(&format!(
            r#"{{"startup_nodes":[{{"host":"127.0.0.1","port":{port}}}],"read_from_replicas":{replicas},"socket_connect_timeout":0.3,"socket_timeout":0.5}}"#
        ));
        let secrets = live_with_reader(manager(&[]), None, Arc::default());
        let wire = wiring();
        let build = build_usage_redis(&config, &wire, &secrets);
        assert_build_deadline(listener, handshake, build).await;
    });
}

#[tokio::test]
async fn live_buffer_propagates_the_manager_connect_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let nodes = format!(r#"[{{"host":"127.0.0.1","port":{port}}}]"#);
    let reader = manager(&[("REDIS_CLUSTER_NODES", &nodes), ("CONNECT_SECONDS", "0.3")]);
    let env = environment(&[
        ("REDIS_SOCKET_CONNECT_TIMEOUT", "os.environ/CONNECT_SECONDS"),
        ("REDIS_SOCKET_TIMEOUT", "0.5"),
    ]);
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec![
            "REDIS_CLUSTER_NODES".to_owned(),
            "CONNECT_SECONDS".to_owned(),
        ]),
        Arc::new(Mutex::new(env)),
    );
    let config = settings(r#"{"general_settings":{"use_redis_transaction_buffer":true}}"#);
    let wire = wiring();
    let build = buffer_redis(&config.general_settings, None, &wire, &secrets);
    assert_build_deadline(listener, "PING", build).await;
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        [
            "REDIS_CLUSTER_NODES",
            "REDIS_CLUSTER_NODES",
            "CONNECT_SECONDS"
        ]
    );
}

fn assert_invalid_timeout(error: &CoordRedisError, expected: &str, value: &str) {
    assert!(matches!(
        error,
        CoordRedisError::Build(RedisCacheWiringError::Connect(RedisCacheError::LiveClient(
            LiveClientError::InvalidSetting { field }
        ))) if *field == expected
    ));
    assert!(!error.client_diagnostic().contains(value));
    assert!(!format!("{error:?}").contains(value));
}

#[tokio::test]
async fn live_usage_rejects_a_negative_manager_deadline_without_echoing_it() {
    let reader = manager(&[("REDIS_SOCKET_CONNECT_TIMEOUT", "-723.5")]);
    let secrets = live_with_reader(reader, None, Arc::default());
    let config = params(r#"{"host":"cache"}"#);
    let error = usage_reads(&config, &secrets).await.unwrap_err();
    assert_invalid_timeout(&error, "socket_connect_timeout", "723.5");
}

#[tokio::test]
async fn live_fallback_checks_the_response_timeout_even_with_a_connect_timeout() {
    let reader = manager(&[
        ("REDIS_HOST", "127.0.0.1"),
        ("REDIS_SOCKET_CONNECT_TIMEOUT", "0.1"),
        ("REDIS_SOCKET_TIMEOUT", "-51.25"),
    ]);
    let secrets = live_with_reader(reader, None, Arc::default());
    let error = fallback_request(&secrets)
        .await
        .err()
        .expect("an invalid response timeout fails before connecting");
    assert_invalid_timeout(&error, "socket_timeout", "51.25");
}

async fn serve_node(stream: TcpStream, port: u16, info_delay: Duration, mut discovery: Duration) {
    sleep(Duration::from_millis(10)).await;
    let mut frames = Framed::new(stream, ValueCodec::default());
    let slots = format!("*1\r\n*3\r\n:0\r\n:16383\r\n*2\r\n$9\r\n127.0.0.1\r\n:{port}\r\n");
    while let Some(Ok(frame)) = frames.next().await {
        let args = from_redis_value::<Vec<String>>(frame).unwrap();
        let reply = match args[0].as_str() {
            "PING" => {
                sleep(discovery).await;
                b"+PONG\r\n".as_slice()
            }
            "CLUSTER" => {
                sleep(discovery).await;
                discovery = Duration::ZERO;
                slots.as_bytes()
            }
            "INFO" => {
                sleep(info_delay).await;
                b"$21\r\nredis_version:8.1.0\r\n\r\n"
            }
            _ => b"+OK\r\n",
        };
        if frames.send(reply.to_vec()).await.is_err() {
            break;
        }
    }
}

async fn redis_node(tasks: &mut JoinSet<()>, info_delay: Duration, discovery: Duration) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tasks.spawn(async move {
        let mut sessions = JoinSet::new();
        while let Ok((stream, _peer)) = listener.accept().await {
            sessions.spawn(serve_node(stream, port, info_delay, discovery));
        }
        sessions.shutdown().await;
    });
    port
}

#[tokio::test]
async fn live_standalone_info_uses_the_longer_response_timeout() {
    let mut tasks = JoinSet::new();
    let port = redis_node(&mut tasks, Duration::from_millis(200), Duration::ZERO).await;
    let config = params(&format!(
        r#"{{"host":"127.0.0.1","port":{port},"socket_connect_timeout":0.1,"socket_timeout":5}}"#
    ));
    let secrets = live_with_reader(manager(&[]), None, Arc::default());
    let cache = build_usage_redis(&config, &wiring(), &secrets)
        .await
        .unwrap();
    assert_eq!(cache.transport.family, RedisCacheFamily::Standalone);
    assert_eq!(
        cache.transport.settings.socket_connect_timeout,
        Some(0.1_f64)
    );
    assert_eq!(cache.redis_major_version, 8);
    let mut workers = JoinSet::new();
    workers.spawn_blocking(move || cache.admin.info());
    let info = workers.join_next().await.unwrap().unwrap().unwrap();
    assert_eq!(
        info.get("redis_version"),
        Some(&InfoValue::Text("8.1.0".to_owned()))
    );
    tasks.shutdown().await;
}

#[rstest]
#[case::slow_info(Duration::from_millis(200), 5.0_f64, 8)]
#[case::stalled_info(Duration::from_secs(3), 0.2_f64, wiring().default_major_version)]
#[tokio::test]
async fn live_fallback_attaches_after_info_outlasts_the_connect_timeout(
    #[case] delay: Duration,
    #[case] response: f64,
    #[case] version: u32,
) {
    let mut tasks = JoinSet::new();
    let port = redis_node(&mut tasks, delay, Duration::ZERO).await;
    let reader = manager(&[
        ("REDIS_HOST", "127.0.0.1"),
        ("REDIS_PORT", &port.to_string()),
        ("REDIS_SOCKET_CONNECT_TIMEOUT", "0.1"),
        ("REDIS_SOCKET_TIMEOUT", &response.to_string()),
    ]);
    let secrets = live_with_reader(reader, None, Arc::default());
    let caches = RecordingCaches::default();
    let attach = UsageAttach {
        caches: caches.usage(),
        default_redis_ttl: None,
    };
    let cache = init_env_fallback(
        &CoordinationLitellmSettings::default(),
        &wiring(),
        &secrets,
        &AdminPing,
        &attach,
    )
    .await
    .expect("the fallback PING can succeed independently of INFO");
    assert_eq!(
        cache.transport.settings.socket_connect_timeout,
        Some(0.1_f64)
    );
    assert_eq!(cache.transport.settings.socket_timeout, Some(response));
    assert_eq!(cache.redis_major_version, version);
    assert!(Arc::ptr_eq(&cache, &caches.spend.caches()[0]));
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_standalone_health_failure_keeps_the_configured_client() {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let config = params(&format!(r#"{{"host":"127.0.0.1","port":{port}}}"#));
    let secrets = live_with_reader(manager(&[]), None, Arc::default());
    let wire = wiring();
    let (result, lines) = capture_async_logs(build_usage_redis(&config, &wire, &secrets)).await;
    let cache = result.unwrap();
    assert_eq!(cache.redis_major_version, wire.default_major_version);
    assert!(lines.iter().any(|line| {
        line.level == Level::ERROR
            && line
                .message
                .contains("Error connecting to Sync Redis client")
    }));
}

#[tokio::test]
async fn live_cluster_discovery_gives_each_reply_its_own_timeout() {
    let mut tasks = JoinSet::new();
    let port = redis_node(&mut tasks, Duration::ZERO, Duration::from_millis(350)).await;
    let config = params(&format!(
        r#"{{"startup_nodes":[{{"host":"127.0.0.1","port":{port}}}],"socket_connect_timeout":0.1,"socket_timeout":0.5}}"#
    ));
    let secrets = live_with_reader(manager(&[]), None, Arc::default());
    let cache = build_usage_redis(&config, &wiring(), &secrets)
        .await
        .unwrap();
    assert_eq!(cache.redis_major_version, 8);
    assert!(cache.admin.ping(None).await.unwrap());
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_cluster_info_timeout_keeps_the_default_version() {
    let mut tasks = JoinSet::new();
    let port = redis_node(&mut tasks, Duration::from_secs(2), Duration::ZERO).await;
    let config = params(&format!(
        r#"{{"startup_nodes":[{{"host":"127.0.0.1","port":{port}}}],"socket_timeout":0.3}}"#
    ));
    let secrets = live_with_reader(manager(&[]), None, Arc::default());
    let wire = wiring();
    let cache = build_usage_redis(&config, &wire, &secrets).await.unwrap();
    assert_eq!(cache.redis_major_version, wire.default_major_version);
    assert!(cache.transport.cluster_client.initialized());
    assert!(cache.admin.ping(None).await.unwrap());
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_cluster_only_fallback_builds_from_the_manager_nodes() {
    let mut tasks = JoinSet::new();
    let port = redis_node(&mut tasks, Duration::ZERO, Duration::ZERO).await;
    let name = "REDIS_CLUSTER_NODES";
    let nodes = format!(r#"[{{"host":"127.0.0.1","port":{port}}}]"#);
    let reader = manager(&[(name, &nodes)]);
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec![name.to_owned()]),
        Arc::default(),
    );
    let cache = build_from_live_environment(&wiring(), &secrets)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cache.transport.family, RedisCacheFamily::Cluster);
    assert_eq!(cache.redis_major_version, 8);
    assert!(cache.admin.ping(None).await.unwrap());
    assert_eq!(reader.reads.lock().unwrap().as_slice(), [name; 2]);
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_cluster_selection_uses_the_manager_and_keeps_an_explicit_timeout() {
    let mut tasks = JoinSet::new();
    let port = redis_node(&mut tasks, Duration::ZERO, Duration::ZERO).await;
    let nodes = format!(r#"[{{"host":"127.0.0.1","port":{port}}}]"#);
    let reader = manager(&[("REDIS_CLUSTER_NODES", &nodes)]);
    let env = environment(&[
        ("REDIS_CLUSTER_NODES", "stale"),
        ("REDIS_SOCKET_TIMEOUT", "invalid"),
    ]);
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec!["REDIS_CLUSTER_NODES".to_owned()]),
        Arc::new(Mutex::new(env)),
    );
    let config = params(r#"{"host":"127.0.0.1","socket_timeout":1.5}"#);
    let cache = build_usage_redis(&config, &wiring(), &secrets)
        .await
        .unwrap();
    assert_eq!(cache.transport.family, RedisCacheFamily::Cluster);
    assert_eq!(cache.transport.settings.socket_timeout, Some(1.5_f64));
    tasks.shutdown().await;
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        ["REDIS_CLUSTER_NODES"]
    );
}

#[tokio::test]
async fn live_db_attaches_the_manager_url() {
    let fixture = RedisFixture::start().await.unwrap();
    let reader = manager(&[("SAVED_URL", fixture.as_ref())]);
    let secrets = live_with_reader(reader, Some(vec!["SAVED_URL".to_owned()]), Arc::default());
    let persisted = block(r#"{"url":"os.environ/SAVED_URL"}"#);
    let caches = RecordingCaches::default();
    let attach = UsageAttach {
        caches: caches.usage(),
        default_redis_ttl: None,
    };
    let redis = init_from_db(
        Some(&persisted),
        &CoordinationLitellmSettings::default(),
        &secrets,
        &wiring(),
        &attach,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(redis.admin.ping(None).await.unwrap());
    assert!(Arc::ptr_eq(&redis, &caches.config.caches()[0]));
}

async fn forward_connections(
    listener: &TcpListener,
    fixture: &RedisFixture,
    bridge: &mut JoinSet<()>,
) {
    let path = fixture.as_ref().strip_prefix("redis+unix://").unwrap();
    while let Ok((mut client, _peer)) = listener.accept().await {
        let mut server = UnixStream::connect(path).await.unwrap();
        bridge.spawn(async move {
            drop(copy_bidirectional(&mut client, &mut server).await);
        });
    }
}

#[tokio::test]
async fn live_fallback_pings_and_attaches_a_manager_held_host() {
    let fixture = RedisFixture::start().await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut bridge = JoinSet::new();
    let caches = RecordingCaches::default();
    let attach = UsageAttach {
        caches: caches.usage(),
        default_redis_ttl: None,
    };
    let redis = {
        let forwarding = forward_connections(&listener, &fixture, &mut bridge);
        let config = CoordinationLitellmSettings::default();
        let cache_wiring = wiring();
        let secrets = hosted_host(port);
        let startup = init_env_fallback(&config, &cache_wiring, &secrets, &AdminPing, &attach);
        let Either::Left((client, _pending)) = select(pin!(startup), pin!(forwarding)).await else {
            panic!("the Redis listener stopped during startup");
        };
        client.unwrap()
    };
    assert!(bridge.len() >= 2);
    assert_eq!(redis.transport.settings.port, Some(i64::from(port)));
    assert!(Arc::ptr_eq(&redis, &caches.spend.caches()[0]));
    bridge.shutdown().await;
}

#[tokio::test]
async fn live_fallback_resolves_inferred_kwargs_through_the_manager() {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let reader = manager(&[
        ("COORD_HOST", "127.0.0.1"),
        ("COORD_PORT", &port.to_string()),
        ("COORD_PASSWORD", "remote-only"),
    ]);
    let env = environment(&[
        ("REDIS_HOST", "os.environ/COORD_HOST"),
        ("REDIS_PASSWORD", "os.environ/COORD_PASSWORD"),
        ("REDIS_PORT", "os.environ/COORD_PORT"),
    ]);
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(
            ["COORD_HOST", "COORD_PORT", "COORD_PASSWORD"]
                .map(str::to_owned)
                .to_vec(),
        ),
        Arc::new(Mutex::new(env)),
    );
    let cache = build_from_live_environment(&wiring(), &secrets)
        .await
        .unwrap()
        .unwrap();
    let connection = &cache.transport.settings;
    assert_eq!(connection.host.as_deref(), Some("127.0.0.1"));
    assert_eq!(connection.port, Some(i64::from(port)));
    assert_eq!(
        connection.password.as_ref().unwrap().expose_secret(),
        "remote-only"
    );
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        ["COORD_HOST", "COORD_PORT", "COORD_PASSWORD"]
    );
}

async fn password_only_redis() -> RedisFixture {
    let fixture = RedisFixture::start().await.unwrap();
    let client = redis::Client::open(fixture.as_ref()).unwrap();
    let mut connection = client.get_multiplexed_async_connection().await.unwrap();
    redis::cmd("CONFIG")
        .arg("SET")
        .arg("requirepass")
        .arg("test-only")
        .query_async::<()>(&mut connection)
        .await
        .unwrap();
    fixture
}

#[tokio::test]
async fn live_fallback_missing_username_uses_password_only_auth() {
    let fixture = password_only_redis().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let env = environment(&[
        ("REDIS_HOST", "127.0.0.1"),
        (
            "REDIS_PORT",
            &listener.local_addr().unwrap().port().to_string(),
        ),
        ("REDIS_USERNAME", "os.environ/MISSING"),
        ("REDIS_AWS_IAM_USER_NAME", "os.environ/REDIS_USERNAME"),
        ("REDIS_PASSWORD", "test-only"),
    ]);
    let reader = manager(&[]);
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec!["MISSING".to_owned()]),
        Arc::new(Mutex::new(env)),
    );
    let mut bridge = JoinSet::new();
    {
        let forwarding = forward_connections(&listener, &fixture, &mut bridge);
        let check = async {
            let cache = build_from_live_environment(&wiring(), &secrets)
                .await
                .unwrap()
                .unwrap();
            assert!(cache.transport.settings.username.is_none());
            assert!(cache.admin.ping(None).await.unwrap());
        };
        assert!(matches!(
            select(pin!(check), pin!(forwarding)).await,
            Either::Left(_)
        ));
    }
    bridge.shutdown().await;
    assert_eq!(reader.reads.lock().unwrap().as_slice(), ["MISSING"]);
}

#[tokio::test]
async fn live_fallback_hides_a_manager_string_instead_of_sentinel_nodes() {
    let reader = manager(&[("REDIS_SENTINEL_NODES", r#""private-sentinel-value""#)]);
    let secrets = live_with_reader(reader, None, Arc::default());
    let caches = RecordingCaches::default();
    let attach = UsageAttach {
        caches: caches.usage(),
        default_redis_ttl: None,
    };
    let (cache, lines) = capture_async_logs(init_env_fallback(
        &CoordinationLitellmSettings::default(),
        &wiring(),
        &secrets,
        &AdminPing,
        &attach,
    ))
    .await;
    assert!(cache.is_none());
    assert!(lines.iter().any(|line| {
        line.level == Level::WARN
            && line
                .message
                .contains("REDIS_SENTINEL_NODES must be a JSON array of Sentinel nodes")
    }));
    assert!(
        lines
            .iter()
            .all(|line| !line.message.contains("private-sentinel-value"))
    );
}

#[tokio::test]
async fn live_buffer_uses_a_manager_held_host() {
    let config = settings(r#"{"general_settings":{"use_redis_transaction_buffer":true}}"#);
    let redis = buffer_redis(
        &config.general_settings,
        None,
        &wiring(),
        &hosted_host(6380),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(redis.transport.settings.host.as_deref(), Some("127.0.0.1"));
    assert_eq!(redis.transport.settings.port, Some(6380));
}

#[tokio::test]
async fn live_fallback_drops_a_host_the_consulted_manager_lacks() {
    let reader = manager(&[]);
    let env = environment(&[("REDIS_HOST", "127.0.0.1")]);
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::new(Mutex::new(env)));
    // A Vault miss raises and falls back to the environment. AWS can return a successful miss.
    {
        let mut state = secrets.lookup.manager.write().unwrap();
        let active = Arc::make_mut(state.as_mut().unwrap());
        active.client =
            SecretManagerClient::AwsSecretManager(Arc::<RecordingReader>::clone(&reader));
        active.system = Some(KeyManagementSystem::AwsSecretManager)
    };
    let caches = RecordingCaches::default();
    let attach = UsageAttach {
        caches: caches.usage(),
        default_redis_ttl: None,
    };
    let probe = RecordingProbe {
        outcome: PingOutcome::Reachable,
    };
    let redis = init_env_fallback(
        &CoordinationLitellmSettings::default(),
        &wiring(),
        &secrets,
        &probe,
        &attach,
    )
    .await;
    assert!(
        reader
            .reads
            .lock()
            .unwrap()
            .iter()
            .any(|name| name == "REDIS_HOST")
    );
    assert!(redis.is_none());
    assert!(caches.calls().is_empty());
}

#[tokio::test]
async fn live_probe_uses_manager_reads_for_the_throwaway_client() {
    let reader = manager(&[("REDIS_CLUSTER_NODES", "bad-nodes")]);
    let secrets = live_with_reader(
        reader,
        Some(vec!["REDIS_CLUSTER_NODES".to_owned()]),
        Arc::default(),
    );
    let probe = UsageRedisProbe {
        wiring: Arc::new(wiring()),
        secrets,
    };
    let mounted = probe.fixture_secrets().unwrap();
    assert!(Arc::ptr_eq(&mounted.lookup, &probe.secrets.lookup));
    assert!(Arc::ptr_eq(
        &mounted.environment,
        &probe.secrets.environment
    ));
    let result = probe.build(&params(r#"{"host":"cache"}"#)).await;
    let failure = result
        .err()
        .expect("malformed manager nodes fail the probe");
    assert!(failure.message.contains("REDIS_CLUSTER_NODES"));
    assert!(!failure.message.contains("bad-nodes"));
}

#[tokio::test]
async fn live_cluster_type_errors_never_quote_manager_values() {
    let reader = manager(&[("REDIS_CLUSTER_NODES", r#""private-cluster-value""#)]);
    let secrets = live_with_reader(reader, None, Arc::default());
    let config = params(r#"{"host":"cache"}"#);
    let error = usage_reads(&config, &secrets).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "REDIS_CLUSTER_NODES must be a JSON array of cluster nodes"
    );
    assert!(!error.client_diagnostic().contains("private-cluster-value"));
    let debug = format!("{error:?}");
    assert!(debug.contains("REDIS_CLUSTER_NODES"));
    assert!(!debug.contains("private-cluster-value"));
}

#[tokio::test]
async fn live_probe_does_not_echo_an_invalid_pool_limit() {
    let reader = manager(&[("REDIS_MAX_CONNECTIONS", "-93463")]);
    let probe = UsageRedisProbe {
        wiring: Arc::new(wiring()),
        secrets: live_with_reader(reader, None, Arc::default()),
    };
    let failure = probe
        .build(&params(r#"{"host":"cache"}"#))
        .await
        .err()
        .expect("a negative Redis pool limit fails client construction");
    assert_eq!(
        failure.message,
        "the coordination Redis client could not be initialized"
    );
    assert!(!failure.message.contains("93463"));
}

#[tokio::test]
async fn live_fallback_reads_a_rotated_eager_name_for_each_override() {
    let key = "REDIS_SSL_PASSWORD";
    let reader = manager(&[(key, "previous")]);
    let env = environment(&[
        ("REDIS_HOST", "127.0.0.1"),
        ("REDIS_PASSWORD", "os.environ/REDIS_SSL_PASSWORD"),
    ]);
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec![key.to_owned()]),
        Arc::new(Mutex::new(env)),
    );
    let (_copy, inferred) = read_through_manager(&secrets, inferred_request)
        .await
        .unwrap();
    let (request, references) = inferred.unwrap();
    assert_eq!(reader.reads.lock().unwrap().as_slice(), [key]);
    reader
        .answers
        .lock()
        .unwrap()
        .insert(key.to_owned(), "current".to_owned());
    let client = client_environment(&request, &secrets, references)
        .await
        .unwrap();
    let settings = resolve_redis_kwargs(request.overrides, ClientKind::Async, &client).unwrap();
    assert_eq!(settings.password.unwrap().expose_secret(), "current");
    assert_eq!(settings.ssl_password.unwrap().expose_secret(), "previous");
    assert_eq!(reader.reads.lock().unwrap().as_slice(), [key; 3]);
}
