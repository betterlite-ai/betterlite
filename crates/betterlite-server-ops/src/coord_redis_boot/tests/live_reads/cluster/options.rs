#![cfg(test)]

use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_client_factories::RedisClient;
use betterlite_redis::redis_client_reuse::error::ClientReuseError;
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_secret_managers::secret_lookup::live::fake::live_with_reader;
use futures_util::FutureExt as _;
use futures_util::future::{Either, select};
use redis::{Client, cmd};
use rstest::rstest;
use secrecy::ExposeSecret as _;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::{
    LiveSecrets, fill_store, forward_connections, manager, password_only_redis, redis_node,
    rotating_pool, rotation, seeds, single_use_seed, working_cluster,
};
use crate::coord_redis_boot::build::{REDIS_CLUSTER_NODES, build_from_live_environment};
use crate::coord_redis_boot::tests::live_reads::hosted_host;
use crate::coord_redis_boot::tests::support::{
    environment, json, params, probe_routes, target, wait_for_health, warmed_usage_redis, wiring,
};
use crate::coordination_redis_routes::test_connection::checked_connection;
use crate::redis_cache_wiring::build::RedisCacheWiring;

#[rstest]
#[case::encoded_host("%31%32%37.0.0.1:PORT")]
#[case::query_port("127.0.0.1?port=PORT")]
#[case::padded_protocol("127.0.0.1:PORT?protocol=%202%20")]
#[case::leading_zero("127.0.0.1:PORT?protocol=02")]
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

#[rstest]
#[case::localhost("127.0.0.1:0", "/?port=PORT")]
#[case::bare_port("127.0.0.1:0", ":PORT")]
#[case::user_query_host("127.0.0.2:0", "alice:secret@/?host=127.0.0.2&port=PORT")]
#[case::user_and_port("127.0.0.2:0", "alice:secret@:PORT/0?host=127.0.0.2")]
#[case::user_and_query("127.0.0.2:0", "alice:secret@?host=127.0.0.2&port=PORT")]
#[case::ipv6("[::1]:0", "/?port=PORT&host=%3A%3A1")]
#[tokio::test]
async fn live_hostless_tcp_url_uses_loopback(#[case] bind: &str, #[case] host: &str) {
    let listener = TcpListener::bind(bind).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let endpoint = host.replace("PORT", &port.to_string());
    let config = params(&format!(r#"{{"url":"redis://{endpoint}"}}"#));
    let secrets = live_with_reader(manager(&[]), None, Arc::default());
    let fixture = RedisFixture::start().await.unwrap();
    if bind == "127.0.0.2:0" {
        create_alice(&fixture, ">secret").await;
    }
    let mut bridge = JoinSet::new();
    let forwarding = forward_connections(&listener, &fixture, &mut bridge);
    let probe = async {
        let cache = warmed_usage_redis(&config, &wiring(), &secrets)
            .await
            .unwrap();
        assert!(cache.admin.ping(None).await.unwrap());
        if bind == "127.0.0.2:0" {
            let resolved = target(&cache).settings;
            assert_eq!(resolved.username.as_deref(), Some("alice"));
            let password = resolved.password.unwrap();
            assert!(matches!(password.expose_secret(), "secret"));
        }
    };
    assert!(matches!(
        select(pin!(probe), pin!(forwarding)).await,
        Either::Left(((), _))
    ));
}

async fn create_alice(fixture: &RedisFixture, password: &str) {
    let client = Client::open(fixture.as_ref()).unwrap();
    let mut admin = client.get_multiplexed_async_connection().await.unwrap();
    cmd("ACL")
        .arg(&["SETUSER", "alice", "on", password, "+@all"])
        .query_async::<()>(&mut admin)
        .await
        .unwrap();
}

#[rstest]
#[case::username("alice@", "password=secret", ">secret")]
#[case::credentials("al%69ce:se%63ret@", "password=wrong&username=other", ">secret")]
#[case::query("", "username=alice&password=secret", ">secret")]
#[case::nopass("alice@", "", "nopass")]
#[tokio::test]
async fn live_unix_url_authenticates_the_acl_user(
    #[case] authority: &str,
    #[case] query: &str,
    #[case] password: &str,
) {
    let fixture = RedisFixture::start().await.unwrap();
    create_alice(&fixture, password).await;
    let path = fixture.as_ref().strip_prefix("redis+unix://").unwrap();
    let config = params(&format!(r#"{{"url":"unix://{authority}{path}?{query}"}}"#));
    let secrets = live_with_reader(manager(&[]), None, Arc::default());
    let cache = warmed_usage_redis(&config, &wiring(), &secrets)
        .await
        .unwrap();
    let opened = cache.transport.async_client().await.unwrap();
    let user: String = opened.query(cmd("ACL").arg("WHOAMI")).await.unwrap();
    assert_eq!(user, "alice");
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
    let mut bridge = JoinSet::new();
    let fixture = RedisFixture::start().await.unwrap();
    {
        let forwarding = forward_connections(&listener, &fixture, &mut bridge);
        let deadline = Duration::from_secs(3);
        assert!(matches!(
            timeout(deadline, select(pin!(checks), pin!(forwarding)))
                .await
                .unwrap(),
            Either::Left(((), _))
        ));
    }
    assert!(bridge.len() >= 2);
    let _closed = timeout(Duration::from_secs(3), bridge.join_all())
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
    assert!(matches!(
        start(200),
        Err(ClientReuseError::Initialization(_))
    ));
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
    fill_store(transport, "other", 199).await;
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

#[derive(Debug, Clone, Copy)]
enum Source {
    Explicit,
    Config,
    Environment,
    Reference,
}

async fn publishing_secrets(source: Source, nodes: &str, common: u16, name: &str) -> LiveSecrets {
    let replacement = seeds(common);
    let lookup = match source {
        Source::Explicit => vec![Some(replacement.as_str())],
        Source::Config | Source::Environment => {
            vec![Some(nodes), Some(replacement.as_str())]
        }
        Source::Reference => Vec::new(),
    };
    let (secrets, _reader) = rotation(REDIS_CLUSTER_NODES, &lookup);
    let mut env = environment(&[("REDIS_HOST", "127.0.0.1")]);
    if matches!(source, Source::Reference) {
        env.insert("REDIS_PORT".to_owned(), format!("os.environ/{name}"));
        env.insert(name.to_owned(), common.to_string());
    }
    *secrets.environment.lock().await = env;
    secrets
}

async fn publish_to(
    source: Source,
    port: u16,
    common: u16,
    name: &str,
    wire: &RedisCacheWiring,
) -> RedisCache {
    let nodes = seeds(port);
    let secrets = publishing_secrets(source, &nodes, common, name).await;
    let cache = match source {
        Source::Explicit => {
            let config = params(&format!(r#"{{"startup_nodes":{nodes}}}"#));
            warmed_usage_redis(&config, wire, &secrets).await.unwrap()
        }
        Source::Config => {
            let config = params(r#"{"host":"127.0.0.1"}"#);
            warmed_usage_redis(&config, wire, &secrets).await.unwrap()
        }
        Source::Environment | Source::Reference => {
            let built = build_from_live_environment(wire, &secrets)
                .await
                .unwrap()
                .unwrap();
            wait_for_health(&built).await;
            built
        }
    };
    if let Some(selected) = &cache.transport.settings.startup_nodes {
        assert_eq!(selected[0].port, i64::from(common));
    } else {
        assert!(matches!(source, Source::Reference));
        assert_eq!(cache.transport.settings.port, Some(i64::from(common)));
    }
    let client = cache.transport.pubsub_client().await.unwrap();
    let reply = client.publish("channel", "message").await.unwrap();
    assert_eq!(reply, i64::from(port));
    cache
}

#[rstest]
#[case::cluster(Source::Explicit)]
#[case::selected(Source::Config)]
#[case::environment(Source::Environment)]
#[case::reference(Source::Reference)]
#[tokio::test]
async fn live_constructor_cache_key_tracks_node_arguments_and_reference_names(
    #[case] source: Source,
) {
    let (mut tasks, port) = working_cluster().await;
    let other = redis_node(&mut tasks, Duration::ZERO, Duration::ZERO).await;
    let wire = wiring();
    let first = publish_to(source, port, port, "SOURCE", &wire).await;
    let destination = if matches!(source, Source::Reference) {
        port
    } else {
        other
    };
    let second = publish_to(source, destination, port, "OTHER", &wire).await;
    assert_ne!(first.transport.cache_key, second.transport.cache_key);
    assert!(first.transport.cache_key.starts_with("async-redis-client-"));
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_probe_disconnect_retains_the_async_cluster_topology() {
    let (mut tasks, port) = working_cluster().await;
    let (bootstrap, owner) = single_use_seed(&mut tasks).await;
    let active = seeds(port);
    let transient = seeds(bootstrap.local_addr().unwrap().port());
    let sync = Some(active.as_str());
    let once = Some(transient.as_str());
    let replies = [None, sync, None, sync, once, once, None, sync, None, sync];
    let (secrets, reader) = rotation(REDIS_CLUSTER_NODES, &replies);
    let routes = probe_routes(&secrets);
    let config = json(r#"{"host":"127.0.0.1","socket_timeout":0.5}"#);
    let check = || checked_connection(&routes, &config);
    assert_eq!(check().await.unwrap().status, "healthy");
    let before = owner.load(Ordering::SeqCst);
    assert!(before > 0);
    assert_eq!(check().await.unwrap().status, "healthy");
    assert!(owner.load(Ordering::SeqCst) > before);
    assert!(bootstrap.accept().now_or_never().is_none());
    assert_eq!(reader.reads.lock().unwrap().len(), replies.len());
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_boolean_environment_and_configuration_share_the_async_client() {
    let (mut tasks, port) = working_cluster().await;
    let active = seeds(port);
    let node = Some(active.as_str());
    let (secrets, reader) = rotation(REDIS_CLUSTER_NODES, &[None, node, None, node, node, node]);
    *secrets.environment.lock().await =
        environment(&[("REDIS_HOST", "127.0.0.1"), ("REDIS_SSL", "False")]);
    let wire = wiring();
    let first = build_from_live_environment(&wire, &secrets)
        .await
        .unwrap()
        .unwrap();
    wait_for_health(&first).await;
    assert!(first.admin.ping(None).await.unwrap());
    assert_eq!(reader.reads.lock().unwrap().len(), 6);
    let (next, rotated) = rotation(REDIS_CLUSTER_NODES, &[None, node, None, node, Some("bad")]);
    let config = params(r#"{"host":"127.0.0.1","ssl":false}"#);
    let second = warmed_usage_redis(&config, &wire, &next).await.unwrap();
    assert_eq!(first.transport.cache_key, second.transport.cache_key);
    assert!(second.admin.ping(None).await.unwrap());
    assert_eq!(rotated.reads.lock().unwrap().len(), 4);
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_manager_password_case_changes_the_cached_client() {
    let (mut tasks, port) = working_cluster().await;
    let wire = wiring();
    let reader = manager(&[
        ("REDIS_HOST", "127.0.0.1"),
        ("REDIS_PORT", &port.to_string()),
        ("REDIS_PASSWORD", "false"),
    ]);
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let build = || build_from_live_environment(&wire, &secrets);
    let first = build().await.unwrap().unwrap();
    wait_for_health(&first).await;
    reader
        .answers
        .lock()
        .unwrap()
        .insert("REDIS_PASSWORD".to_owned(), "FALSE".to_owned());
    let second = build().await.unwrap().unwrap();
    wait_for_health(&second).await;
    assert_ne!(first.transport.cache_key, second.transport.cache_key);
    assert!(!Arc::ptr_eq(
        &first.transport.entry().unwrap(),
        &second.transport.entry().unwrap()
    ));
    let updated = target(&second).settings.password.unwrap();
    assert!(matches!(updated.expose_secret(), "FALSE"));
    tasks.shutdown().await;
}
