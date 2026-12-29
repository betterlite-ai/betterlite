#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use betterlite_redis::redis_client_factories::dispatch::build_client;
use betterlite_redis::redis_connection_settings::model::settings::{ClientKind, RedisOverrides};
use betterlite_redis::redis_connection_settings::resolve::{ClientMode, resolve_redis_kwargs};
use betterlite_secret_managers::secret_lookup::live::fake::live_with_reader;
use futures_util::future::join;
use futures_util::{SinkExt as _, StreamExt as _};
use redis::from_redis_value;
use rstest::rstest;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tracing::Level;

use super::{answer_held_ping, rotation};
use crate::coord_redis_boot::build::seeds::recheck_cluster;
use crate::coord_redis_boot::build::{REDIS_CLUSTER_NODES, build_usage_redis};
use crate::coord_redis_boot::tests::live_reads::node::await_command;
use crate::coord_redis_boot::tests::live_reads::{manager, working_cluster};
use crate::coord_redis_boot::tests::support::{
    PingFailures, capture_logs, environment, messages, params, wiring,
};

#[tokio::test]
async fn live_warm_ping_timeout_reopens_only_the_socket() {
    let (mut tasks, port) = working_cluster().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sync = port.to_string();
    let pooled = listener.local_addr().unwrap().port().to_string();
    let normal = Some(sync.as_str());
    let target = Some(pooled.as_str());
    let replies = [normal, normal, target, normal, normal, normal];
    let (secrets, reader) = rotation("REDIS_PORT", &replies);
    let mut wire = wiring();
    let failures = Arc::new(PingFailures::default());
    wire.hooks = Arc::<PingFailures>::clone(&failures);
    let config = params(r#"{"host":"127.0.0.1","socket_timeout":0.3}"#);
    let build = async {
        let first = build_usage_redis(&config, &wire, &secrets).await.unwrap();
        assert!(failures.0.lock().unwrap().is_empty());
        let next = build_usage_redis(&config, &wire, &secrets).await.unwrap();
        assert_eq!(failures.0.lock().unwrap()[0].0, "async_ping");
        assert!(next.admin.ping(None).await.unwrap());
        assert!(first.admin.ping(None).await.unwrap());
    };
    let serve = async {
        let mut held = await_command(&listener, "PING").await;
        held.send(b"+PONG\r\n".to_vec()).await.unwrap();
        let frame = held.next().await.unwrap().unwrap();
        assert_eq!(from_redis_value::<Vec<String>>(frame).unwrap(), ["PING"]);
        // Withhold the warm response until both callers use the replacement connection.
        let mut fresh = await_command(&listener, "PING").await;
        fresh.send(b"+PONG\r\n".to_vec()).await.unwrap();
        answer_held_ping(&mut fresh).await;
        drop(held);
    };
    timeout(Duration::from_secs(3), join(build, serve))
        .await
        .unwrap();
    assert_eq!(reader.reads.lock().unwrap().as_slice(), ["REDIS_PORT"; 6]);
    tasks.shutdown().await;
}

#[rstest]
#[case::cluster(true)]
#[case::direct(false)]
#[tokio::test]
async fn live_valid_tls_query_options_warn_by_name(#[case] cluster: bool) {
    let url = "rediss://127.0.0.1:6379?ssl_min_version=771&ssl_include_verify_flags=VERIFY_X509_STRICT&ssl_exclude_verify_flags=VERIFY_CRL_CHECK_LEAF";
    let mut env = environment(&[("REDIS_URL", url)]);
    if cluster {
        env.insert(REDIS_CLUSTER_NODES.to_owned(), "[]".to_owned());
    }
    let mode = ClientMode::Coordination(ClientKind::Sync);
    let mut settings = resolve_redis_kwargs(RedisOverrides::default(), mode, &env).unwrap();
    let secrets = live_with_reader(manager(&[]), None, Arc::default());
    recheck_cluster(&mut settings, &secrets).await.unwrap();
    let record = build_client(&settings, ClientKind::Sync).unwrap();
    let mut workers = JoinSet::new();
    workers.spawn_blocking(move || {
        let wire = wiring();
        let (endpoint, lines) = capture_logs(|| wire.factory.blocking_endpoint(&record));
        endpoint.unwrap();
        messages(&lines, Level::WARN).join(" ")
    });
    let warnings = workers.join_next().await.unwrap().unwrap();
    assert!(warnings.contains("ssl_min_version"));
    assert!(warnings.contains("ssl_include_verify_flags"));
    assert!(warnings.contains("ssl_exclude_verify_flags"));
    assert!(!warnings.contains("VERIFY_X509_STRICT"));
}
