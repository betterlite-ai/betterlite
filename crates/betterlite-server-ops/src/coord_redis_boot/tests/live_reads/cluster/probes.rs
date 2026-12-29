#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use betterlite_redis::redis_client_factories::dispatch::build_client;
use betterlite_redis::redis_connection_settings::model::scalars::PassthroughValue;
use betterlite_redis::redis_connection_settings::model::settings::{ClientKind, RedisOverrides};
use betterlite_redis::redis_connection_settings::resolve::{ClientMode, resolve_redis_kwargs};
use betterlite_secret_managers::secret_lookup::live::fake::live_with_reader;
use futures_util::future::join;
use futures_util::{FutureExt as _, SinkExt as _, StreamExt as _};
use redis::{ValueCodec, from_redis_value};
use rstest::rstest;
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_util::codec::Framed;
use tracing::Level;

use super::{answer_held_ping, rotating_pool};
use crate::coord_redis_boot::build::REDIS_CLUSTER_NODES;
use crate::coord_redis_boot::build::seeds::recheck_cluster;
use crate::coord_redis_boot::tests::live_reads::manager;
use crate::coord_redis_boot::tests::live_reads::node::await_command;
use crate::coord_redis_boot::tests::support::{
    PingFailures, capture_logs, environment, messages, params, warmed_usage_redis, wiring,
};

async fn await_warm_ping(socket: &mut Framed<TcpStream, ValueCodec>) {
    socket.send(b"+PONG\r\n".to_vec()).await.unwrap();
    let frame = socket.next().await.unwrap().unwrap();
    assert_eq!(from_redis_value::<Vec<String>>(frame).unwrap(), ["PING"]);
}

fn assert_ping_failure(failures: &PingFailures, reply: Option<&str>) {
    let events = failures.0.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, "async_ping");
    if let Some(error) = reply {
        let detail = error.split_once(' ').map_or(error, |(_, text)| text);
        assert!(events[0].1.contains(detail));
    }
}

#[rstest]
#[case::cold(false, 4, "NOPERM ping denied")]
#[case::warm(true, 6, "NOPERM ping denied")]
#[case::noauth(true, 6, "NOAUTH Authentication required.")]
#[case::wrongpass(true, 6, "WRONGPASS invalid credentials")]
#[case::loading(true, 6, "LOADING Redis is loading")]
#[tokio::test]
async fn live_denied_health_ping_keeps_the_socket_for_del(
    #[case] warm: bool,
    #[case] reads: usize,
    #[case] error_reply: &str,
) {
    let (mut tasks, listener, secrets, reader) = rotating_pool().await;
    let mut wire = wiring();
    let failures = Arc::new(PingFailures::default());
    wire.hooks = Arc::<PingFailures>::clone(&failures);
    let config = params(r#"{"host":"127.0.0.1"}"#);
    let serve = async {
        let mut socket = await_command(&listener, "PING").await;
        if warm {
            await_warm_ping(&mut socket).await;
        }
        let denied = format!("-{error_reply}\r\n");
        socket.send(denied.into_bytes()).await.unwrap();
        let command = socket.next().await.unwrap().unwrap();
        let args = from_redis_value::<Vec<String>>(command).unwrap();
        assert_eq!(args, ["DEL", "permitted"]);
        socket.send(b":1\r\n".to_vec()).await.unwrap();
    };
    let delete = async {
        if warm {
            warmed_usage_redis(&config, &wire, &secrets).await.unwrap();
        }
        let cache = warmed_usage_redis(&config, &wire, &secrets).await.unwrap();
        cache.admin.async_delete_cache("permitted").await.unwrap()
    };
    let ((), count) = timeout(Duration::from_secs(3), join(serve, delete))
        .await
        .unwrap();
    assert!(listener.accept().now_or_never().is_none());
    tasks.shutdown().await;
    assert_eq!(count, 1);
    assert_eq!(reader.reads.lock().unwrap().len(), reads);
    assert_ping_failure(&failures, Some(error_reply));
}

#[tokio::test]
async fn live_warm_ping_timeout_preserves_the_target_and_discards_the_late_reply() {
    let (mut tasks, listener, secrets, reader) = rotating_pool().await;
    let mut wire = wiring();
    let failures = Arc::new(PingFailures::default());
    wire.hooks = Arc::<PingFailures>::clone(&failures);
    let config = params(r#"{"host":"127.0.0.1","socket_timeout":0.3}"#);
    let build = async {
        let first = warmed_usage_redis(&config, &wire, &secrets).await.unwrap();
        assert!(failures.0.lock().unwrap().is_empty());
        let next = warmed_usage_redis(&config, &wire, &secrets).await.unwrap();
        assert!(next.admin.ping(None).await.unwrap());
        assert!(first.admin.ping(None).await.unwrap());
    };
    let serve = async {
        let mut held = await_command(&listener, "PING").await;
        await_warm_ping(&mut held).await;
        let frame = held.next().await.unwrap().unwrap();
        assert_eq!(from_redis_value::<Vec<String>>(frame).unwrap(), ["PING"]);
        held.send(b"+LATE\r\n+PONG\r\n".to_vec()).await.unwrap();
        answer_held_ping(&mut held).await;
    };
    timeout(Duration::from_secs(3), join(build, serve))
        .await
        .unwrap();
    assert!(listener.accept().now_or_never().is_none());
    assert_eq!(reader.reads.lock().unwrap().as_slice(), ["REDIS_PORT"; 6]);
    tasks.shutdown().await;
    assert_ping_failure(&failures, None);
}

#[rstest]
#[case::short_false("f", false)]
#[case::short_no("N", false)]
#[case::short_true("T", true)]
#[case::short_yes("y", true)]
#[case::negative("FaLsE", false)]
#[case::positive("yEs", true)]
#[case::zero("0", false)]
#[case::one("1", true)]
#[case::switch("off", true)]
#[case::other("some-value", true)]
#[case::negative_word("nO", false)]
#[case::padded("%20false%20", true)]
#[tokio::test]
async fn live_cluster_url_flags(#[case] input: &str, #[case] enabled: bool) {
    let url = format!("rediss://cache?socket_keepalive={input}&ssl_check_hostname={input}");
    let env = environment(&[("REDIS_URL", &url), (REDIS_CLUSTER_NODES, "[]")]);
    let mode = ClientMode::Coordination(ClientKind::Sync);
    let mut settings = resolve_redis_kwargs(RedisOverrides::default(), mode, &env).unwrap();
    let secrets = live_with_reader(manager(&[]), None, Arc::default());
    recheck_cluster(&mut settings, &secrets).await.unwrap();
    assert_eq!(settings.socket_keepalive, Some(enabled));
    assert_eq!(
        settings.passthrough["ssl_check_hostname"],
        PassthroughValue::Bool(enabled)
    );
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
