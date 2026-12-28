#![cfg(test)]

use std::sync::Arc;

use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::secret_reads::ENVIRONMENT_KWARGS;
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_types::KeyManagementSystem;
use betterlite_server_management::proxy_request_contracts::coordination_redis::BoolOrText;
use secrecy::ExposeSecret as _;
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, UnixStream};
use tokio::sync::Mutex;
use tokio::task::JoinSet;

use super::support::{
    PingOutcome, RecordingCaches, RecordingProbe, block, environment, params, settings, wiring,
};
use crate::coord_redis_boot::attach::UsageAttach;
use crate::coord_redis_boot::build::usage_reads;
use crate::coord_redis_boot::env_refs::{ReferenceRead, resolve_params};
use crate::coord_redis_boot::error::CoordRedisError;
use crate::coord_redis_boot::init::{
    AdminPing, buffer_redis, init_env_fallback, init_from_config, init_from_db,
};
use crate::coord_redis_boot::settings::CoordinationLitellmSettings;
use crate::coordination_redis_routes::probe::{DisposableRedisFactory as _, UsageRedisProbe};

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
    let resolved = resolve_params(&config, &ReferenceRead::Secret(&secrets))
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
    let error = resolve_params(&config, &ReferenceRead::Secret(&secrets))
        .await
        .unwrap_err();
    assert!(matches!(error, CoordRedisError::Params(_)));
    assert!(error.to_string().contains("password"));
    assert!(!error.to_string().to_lowercase().contains("true"));
    let flags = block(r#"{"ssl":"os.environ/FLAG","aws_iam_auth":"os.environ/COORD_PASSWORD"}"#);
    let resolved = resolve_params(&flags, &ReferenceRead::Secret(&secrets))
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
    let mut expected = ENVIRONMENT_KWARGS
        .map(|kwarg| format!("REDIS_{}", kwarg.to_uppercase()))
        .to_vec();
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
    let reader = manager(&[("REDIS_CLUSTER_NODES", "broken")]);
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let config = params(
        r#"{"startup_nodes":[{"host":"cache","port":6380}],"service_name":"main","sentinel_password":"explicit"}"#,
    );
    let (_copy, family) = usage_reads(&config, &secrets).await.unwrap();
    assert_eq!(family, RedisCacheFamily::Cluster);
    let reads = reader.reads.lock().unwrap();
    assert!(
        !reads
            .iter()
            .any(|name| name == "REDIS_SERVICE_NAME" || name == "REDIS_SENTINEL_PASSWORD")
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
        reader.reads.lock().unwrap().last().map(String::as_str),
        Some("REDIS_CLUSTER_NODES")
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
        reader.reads.lock().unwrap().last().map(String::as_str),
        Some("REDIS_CLUSTER_NODES")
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

#[tokio::test]
async fn live_fallback_pings_and_attaches_a_manager_held_host() {
    // The fixture only exposes a Unix socket, so forward the host and port connection to it.
    let fixture = RedisFixture::start().await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut bridge = JoinSet::new();
    bridge.spawn(async move {
        let (mut client, _peer) = listener.accept().await.unwrap();
        let path = fixture.as_ref().strip_prefix("redis+unix://").unwrap();
        let mut server = UnixStream::connect(path).await.unwrap();
        drop(copy_bidirectional(&mut client, &mut server).await);
    });
    let caches = RecordingCaches::default();
    let attach = UsageAttach {
        caches: caches.usage(),
        default_redis_ttl: None,
    };
    let redis = init_env_fallback(
        &CoordinationLitellmSettings::default(),
        &wiring(),
        &hosted_host(port),
        &AdminPing,
        &attach,
    )
    .await
    .unwrap();
    assert_eq!(redis.transport.settings.port, Some(i64::from(port)));
    assert!(Arc::ptr_eq(&redis, &caches.spend.caches()[0]));
    bridge.shutdown().await;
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
        active.system = Some(KeyManagementSystem::AwsSecretManager);
    }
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
    let result = probe.build(&params(r#"{"host":"cache"}"#)).await;
    let failure = result
        .err()
        .expect("malformed manager nodes fail the probe");
    assert!(failure.message.contains("REDIS_CLUSTER_NODES"));
    assert!(!failure.message.contains("bad-nodes"));
}
