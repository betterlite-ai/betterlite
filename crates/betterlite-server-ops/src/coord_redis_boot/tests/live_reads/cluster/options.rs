#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use betterlite_redis::redis_client_factories::RedisClient;
use betterlite_redis::redis_client_reuse::error::ClientReuseError;
use betterlite_secret_managers::secret_lookup::live::fake::live_with_reader;
use futures_util::future::join;
use futures_util::{SinkExt as _, StreamExt as _};
use rstest::rstest;
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::{
    answer_held_ping, await_command, fill_store, manager, password_only_redis, redis_node,
    rotating_pool, rotation, seeds, working_cluster,
};
use crate::coord_redis_boot::build::{REDIS_CLUSTER_NODES, build_from_live_environment};
use crate::coord_redis_boot::tests::live_reads::hosted_host;
use crate::coord_redis_boot::tests::support::{
    json, params, probe_routes, target, warmed_usage_redis, wiring,
};
use crate::coordination_redis_routes::test_connection::checked_connection;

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
    let cache = warmed_usage_redis(&config, &wiring(), &secrets)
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
    let cache = warmed_usage_redis(&config, &wiring(), &secrets)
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
    let cache = warmed_usage_redis(&config, &wiring(), &secrets)
        .await
        .unwrap();
    let RedisClient::Cluster(group) = &target(&cache).record else {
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

#[tokio::test]
async fn live_concurrent_misses_are_bounded_independently_of_working_clients() {
    let (mut tasks, port) = working_cluster().await;
    let wire = wiring();
    let config = params(&format!(r#"{{"host":"127.0.0.1","port":{port}}}"#));
    let (secrets, reader) = rotation(REDIS_CLUSTER_NODES, &[None; 6]);
    let cache = warmed_usage_redis(&config, &wire, &secrets).await.unwrap();
    let start = |index: u16| wire.store.entry(&index.to_string());
    let waiting = (0_u16..200)
        .map(|index| start(index).unwrap())
        .collect::<Vec<_>>();
    assert!(Arc::ptr_eq(&start(0).unwrap(), &waiting[0]));
    assert!(matches!(start(200), Err(ClientReuseError::Initialization)));
    assert!(cache.admin.ping(None).await.unwrap());
    assert_eq!(reader.reads.lock().unwrap().len(), 5);
    drop(waiting);
    let retried = start(200).unwrap();
    assert!(Arc::ptr_eq(&retried, &start(200).unwrap()));
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_cache_identity_excludes_namespace_and_flush_size_but_tracks_endpoints() {
    let (mut tasks, port) = working_cluster().await;
    let second = redis_node(&mut tasks, Duration::ZERO, Duration::ZERO).await;
    let wire = wiring();
    let secrets = live_with_reader(manager(&[]), None, Arc::default());
    let base = params(&format!(r#"{{"host":"127.0.0.1","port":{port}}}"#));
    let extra = params(&format!(
        r#"{{"host":"127.0.0.1","port":{port},"namespace":"private","redis_flush_size":10}}"#
    ));
    let first = warmed_usage_redis(&base, &wire, &secrets).await.unwrap();
    let named = warmed_usage_redis(&extra, &wire, &secrets).await.unwrap();
    assert_eq!(first.transport.cache_key, named.transport.cache_key);
    assert_eq!(named.namespace.as_deref(), Some("private"));
    let first_env = hosted_host(port);
    let second_env = hosted_host(second);
    let left = build_from_live_environment(&wire, &first_env)
        .await
        .unwrap()
        .unwrap();
    let right = build_from_live_environment(&wire, &second_env)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(left.transport.cache_key, right.transport.cache_key);
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_removing_a_regular_client_preserves_coordination_eviction_order() {
    let (mut tasks, port) = working_cluster().await;
    let wire = wiring();
    let config = params(&format!(r#"{{"host":"127.0.0.1","port":{port}}}"#));
    let secrets = live_with_reader(manager(&[]), None, Arc::default());
    let cache = warmed_usage_redis(&config, &wire, &secrets).await.unwrap();
    let transport = &cache.transport;
    let first = transport.entry().unwrap();
    fill_store(transport).await;
    let removed = wire.store.entry("other-1").unwrap();
    wire.store.remove("other-1");
    assert!(!Arc::ptr_eq(
        &removed,
        &wire.store.entry("other-1").unwrap()
    ));
    let open = |key| {
        wire.store
            .get_or_open(key, &wire.factory, &transport.async_record, None)
    };
    open("next").await.unwrap();
    assert!(Arc::ptr_eq(&first, &transport.entry().unwrap()));
    open("last").await.unwrap();
    assert!(!Arc::ptr_eq(&first, &transport.entry().unwrap()));
    tasks.shutdown().await;
}
