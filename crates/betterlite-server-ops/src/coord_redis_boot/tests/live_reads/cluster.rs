#![cfg(test)]

use std::collections::VecDeque;
use std::pin::pin;
use std::sync::{Arc, Mutex};

use betterlite_redis::redis_client_factories::RedisClient;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::live_with_reader;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::protocols::SyncSecretReader;
use betterlite_test_ports::refused_port::RefusedPort;
use futures_util::future::{Either, select};
use secrecy::SecretString;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tracing::Level;

use super::{forward_connections, manager, working_cluster};
use crate::coord_redis_boot::attach::UsageAttach;
use crate::coord_redis_boot::build::{
    REDIS_CLUSTER_NODES, build_from_live_environment, build_usage_redis,
};
use crate::coord_redis_boot::error::CoordRedisError;
use crate::coord_redis_boot::init::{buffer_redis, init_env_fallback};
use crate::coord_redis_boot::settings::CoordinationLitellmSettings;
use crate::coord_redis_boot::tests::support::{
    PingOutcome, RecordingCaches, RecordingProbe, capture_async_logs, connection_verdict, messages,
    params, settings, wiring,
};

struct Rotation {
    replies: Mutex<VecDeque<Option<String>>>,
    reads: Mutex<Vec<String>>,
}

impl SyncSecretReader for Rotation {
    fn sync_read_secret(&self, name: &str) -> Option<SecretString> {
        self.reads.lock().unwrap().push(name.to_owned());
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap()
            .map(SecretString::from)
    }
}

fn rotation(replies: &[Option<&str>]) -> (LiveSecrets, Arc<Rotation>) {
    let reader = Arc::new(Rotation {
        replies: Mutex::new(
            replies
                .iter()
                .map(|value| value.map(str::to_owned))
                .collect(),
        ),
        reads: Mutex::default(),
    });
    let secrets = live_with_reader(
        manager(&[]),
        Some(vec![REDIS_CLUSTER_NODES.to_owned()]),
        Arc::default(),
    );
    {
        let mut state = secrets.lookup.manager.write().unwrap();
        let active = Arc::make_mut(state.as_mut().unwrap());
        active.client = SecretManagerClient::Vault(Arc::<Rotation>::clone(&reader));
    }
    (secrets, reader)
}

fn seeds(port: u16) -> String {
    format!(r#"[{{"host":"127.0.0.1","port":{port}}}]"#)
}

#[tokio::test]
async fn live_probe_follows_rotation() {
    let (mut tasks, port) = working_cluster().await;
    let refused = RefusedPort::bind().unwrap();
    let first = seeds(port);
    let last = seeds(refused.address.port());
    let replies = [
        None,
        Some(first.as_str()),
        Some(&first),
        Some(&first),
        Some(&last),
        Some(&last),
    ];
    let (secrets, reader) = rotation(&replies);
    let config = r#"{"host":"127.0.0.1"}"#;
    let response = connection_verdict(&secrets, config).await;
    assert_eq!(response.status, "unhealthy");
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        [REDIS_CLUSTER_NODES; 6]
    );

    let (live, _reader) = rotation(&replies);
    let cache = build_usage_redis(&params(config), &wiring(), &live)
        .await
        .unwrap();
    assert_eq!(cache.transport.family, RedisCacheFamily::Standalone);
    assert_eq!(cache.redis_major_version, 8);
    assert!(cache.transport.pool.is_none());
    let RedisClient::Cluster(record) = &cache.transport.async_record else {
        panic!("the final read still names a cluster");
    };
    assert_eq!(
        record.startup_nodes[0].port,
        i64::from(refused.address.port())
    );
    assert_eq!(record.health_check_interval, Some(25));
    assert_eq!(record.socket_keepalive, Some(true));
    assert!(record.isolation.is_some());
    assert!(cache.admin.ping(None).await.is_err());
    let mut workers = JoinSet::new();
    workers.spawn_blocking(move || cache.admin.sync_ping(None));
    assert!(workers.join_next().await.unwrap().unwrap().unwrap());
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_empty_async_seeds() {
    let (mut tasks, port) = working_cluster().await;
    let first = seeds(port);
    let empty = Some("[]");
    let (secrets, reader) = rotation(&[None, Some(&first), Some(&first), empty, empty, empty]);
    let direct = RedisFixture::start().await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let direct_port = listener.local_addr().unwrap().port();
    let config = format!(r#"{{"host":"127.0.0.1","port":{direct_port}}}"#);
    let mut bridge = JoinSet::new();
    {
        let forwarding = forward_connections(&listener, &direct, &mut bridge);
        let probe = connection_verdict(&secrets, &config);
        let Either::Left((response, _pending)) = select(pin!(probe), pin!(forwarding)).await else {
            panic!("the direct listener stopped");
        };
        assert_eq!(response.status, "unhealthy");
    }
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
    let (secrets, reader) = rotation(&[None, Some("[]"), None, None, None, None]);
    let config = params(&format!(r#"{{"url":"redis://127.0.0.1:{port}"}}"#));
    let cache = build_usage_redis(&config, &wiring(), &secrets)
        .await
        .unwrap();
    assert_eq!(cache.redis_major_version, 8);
    assert_eq!(cache.transport.family, RedisCacheFamily::Standalone);
    assert!(matches!(cache.transport.async_record, RedisClient::Url(_)));
    assert!(cache.transport.pool.is_some());
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        [REDIS_CLUSTER_NODES; 6]
    );
    let mut workers = JoinSet::new();
    workers.spawn_blocking(move || cache.admin.sync_ping(None));
    assert!(workers.join_next().await.unwrap().unwrap().unwrap());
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
    let reads = reader.reads.lock().unwrap();
    assert!(reads.ends_with(&[
        "REDIS_AZURE_AD_TOKEN".to_owned(),
        REDIS_CLUSTER_NODES.to_owned()
    ]));
    drop(reads);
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
