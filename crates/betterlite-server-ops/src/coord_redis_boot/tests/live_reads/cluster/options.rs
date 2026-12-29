#![cfg(test)]

use std::future::pending;
use std::sync::Arc;
use std::time::Duration;

use betterlite_redis::redis_client_factories::RedisClient;
use betterlite_redis::redis_client_reuse::error::ClientReuseError;
use betterlite_redis::redis_client_reuse::store::{AsyncTarget, ClientEntry, ClientInitializer};
use betterlite_redis::redis_client_reuse::transport::{RedisCacheFamily, RedisTransport};
use betterlite_redis::redis_connection_settings::model::settings::RedisConnectionSettings;
use betterlite_secret_managers::secret_lookup::live::fake::live_with_reader;
use futures_util::future::{BoxFuture, join};
use futures_util::{FutureExt as _, SinkExt as _, StreamExt as _};
use rstest::rstest;
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::{
    answer_held_ping, await_command, manager, password_only_redis, rotating_pool, rotation, seeds,
    working_cluster,
};
use crate::coord_redis_boot::build::{REDIS_CLUSTER_NODES, build_usage_redis};
use crate::coord_redis_boot::tests::support::{json, params, probe_routes, wiring};
use crate::coordination_redis_routes::test_connection::checked_connection;
use crate::redis_cache_wiring::build::RedisCacheWiring;

#[rstest]
#[case::query_port("127.0.0.1?port=PORT")]
#[case::query_endpoint("/?host=127.0.0.1&port=PORT")]
#[case::authority("127.0.0.1:PORT?host=invalid.invalid&port=0")]
#[case::encoded_db("127.0.0.1:PORT/%30")]
#[case::first_protocol("127.0.0.1:PORT?protocol=&protocol=2&protocol=invalid")]
#[tokio::test]
async fn live_url_cluster_discovery_uses_the_effective_endpoint(#[case] address: &str) {
    let (mut tasks, port) = working_cluster().await;
    let (secrets, _reader) = rotation(REDIS_CLUSTER_NODES, &[None, Some("[]"), None]);
    let endpoint = address.replace("PORT", &port.to_string());
    let config = params(&format!(r#"{{"url":"redis://{endpoint}"}}"#));
    let cache = build_usage_redis(&config, &wiring(), &secrets)
        .await
        .unwrap();
    assert_eq!(cache.redis_major_version, 8);
    assert!(cache.admin.ping(None).await.unwrap());
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_unix_url_uses_the_query_password() {
    let fixture = password_only_redis("cache%20pass").await;
    let url = fixture.as_ref().strip_prefix("redis+").unwrap();
    let config = params(&format!(r#"{{"url":"{url}?password=cache%2520pass"}}"#));
    let secrets = live_with_reader(manager(&[]), None, Arc::default());
    let cache = build_usage_redis(&config, &wiring(), &secrets)
        .await
        .unwrap();
    assert!(cache.admin.ping(None).await.unwrap());
    let mut workers = JoinSet::new();
    workers.spawn_blocking(move || cache.admin.sync_ping(None));
    assert!(workers.join_next().await.unwrap().unwrap().unwrap());
}

#[rstest]
#[case::negative(-1, 1)]
#[case::large(i64::MAX, 0)]
#[case::minimum(i64::MIN, 0)]
#[case::max_counter(i64::from(u32::MAX), u32::MAX)]
#[tokio::test]
async fn live_async_cluster_accepts_signed_steps(#[case] steps: i64, #[case] period: u32) {
    let (mut tasks, port) = working_cluster().await;
    let active = seeds(port);
    let config = params(&format!(
        r#"{{"startup_nodes":{active},"reinitialize_steps":{steps},"db":0,"path":""}}"#
    ));
    let secrets = live_with_reader(manager(&[]), None, Arc::default());
    let cache = build_usage_redis(&config, &wiring(), &secrets)
        .await
        .unwrap();
    let RedisClient::Cluster(group) = &cache.transport.async_record else {
        panic!("signed reinitialization steps must produce a cluster client");
    };
    assert_eq!(group.isolation.unwrap().reinitialize_steps, period);
    assert!(cache.admin.ping(None).await.unwrap());
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_consecutive_probes_keep_the_resolved_async_target() {
    let (mut tasks, listener, secrets, reader) = rotating_pool().await;
    let routes = probe_routes(&secrets);
    let config = json(r#"{"host":"127.0.0.1"}"#);
    let checks = async {
        let first = checked_connection(&routes, &config).await.unwrap();
        assert_eq!(first.status, "healthy");
        assert_eq!(reader.reads.lock().unwrap().len(), 4);
        let second = checked_connection(&routes, &config).await.unwrap();
        assert_eq!(second.status, "healthy");
        assert_eq!(reader.reads.lock().unwrap().len(), 6);
    };
    let sockets = async {
        let mut original = await_command(&listener, "PING").await;
        original.send(b"+PONG\r\n".to_vec()).await.unwrap();
        answer_held_ping(&mut original).await;
        assert!(original.next().await.is_none());
        let mut fresh = await_command(&listener, "PING").await;
        fresh.send(b"+PONG\r\n".to_vec()).await.unwrap();
        answer_held_ping(&mut fresh).await;
        assert!(fresh.next().await.is_none());
    };
    timeout(Duration::from_secs(3), join(checks, sockets))
        .await
        .unwrap();
    tasks.shutdown().await;
}

struct PendingTarget;

impl ClientInitializer for PendingTarget {
    fn resolve(&self) -> BoxFuture<'_, Result<Box<AsyncTarget>, ClientReuseError>> {
        Box::pin(pending())
    }
}

async fn pending_miss(
    wire: &RedisCacheWiring,
    index: u16,
) -> Result<Arc<ClientEntry>, ClientReuseError> {
    let settings = RedisConnectionSettings {
        host: Some("localhost".to_owned()),
        ..RedisConnectionSettings::default()
    };
    let mut transport = RedisTransport::new(
        settings,
        RedisCacheFamily::Standalone,
        Arc::clone(&wire.factory),
        Arc::clone(&wire.store),
        None,
    )?;
    transport
        .prepare(index.to_string(), Box::new(PendingTarget), None)
        .await
}

#[tokio::test]
async fn live_concurrent_misses_are_bounded_independently_of_working_clients() {
    let (mut tasks, port) = working_cluster().await;
    let wire = wiring();
    let config = params(&format!(r#"{{"host":"127.0.0.1","port":{port}}}"#));
    let (secrets, reader) = rotation(REDIS_CLUSTER_NODES, &[None; 6]);
    let cache = build_usage_redis(&config, &wire, &secrets).await.unwrap();
    let start = |index| Box::pin(pending_miss(&wire, index));
    let waiting = (0_u16..200)
        .map(|index| {
            let mut job = start(index);
            assert!(job.as_mut().now_or_never().is_none());
            job
        })
        .collect::<Vec<_>>();
    assert!(start(0).now_or_never().is_none());
    assert!(matches!(
        start(200).now_or_never(),
        Some(Err(ClientReuseError::Initialization))
    ));
    assert!(cache.admin.ping(None).await.unwrap());
    assert_eq!(reader.reads.lock().unwrap().len(), 5);
    drop(waiting);
    assert!(start(200).now_or_never().is_none());
    tasks.shutdown().await;
}
