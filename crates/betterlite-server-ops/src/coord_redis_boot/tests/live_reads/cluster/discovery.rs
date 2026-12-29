#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use betterlite_redis::redis_client_factories::dispatch::build_client;
use betterlite_redis::redis_connection_settings::model::settings::{ClientKind, RedisOverrides};
use betterlite_redis::redis_connection_settings::resolve::resolve_redis_kwargs;
use betterlite_redis::redis_live_client::LiveClientError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use futures_util::future::join;
use futures_util::{SinkExt as _, StreamExt as _};
use redis::{ValueCodec, cmd, from_redis_value};
use rstest::rstest;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_util::codec::Framed;

use super::{
    Rotation, answer_held_ping, await_command, repeat_slots, rotation, seeds, working_cluster,
};
use crate::coord_redis_boot::attach::UsageAttach;
use crate::coord_redis_boot::build::{REDIS_CLUSTER_NODES, build_usage_redis};
use crate::coord_redis_boot::init::{AdminPing, buffer_redis, init_env_fallback};
use crate::coord_redis_boot::settings::CoordinationLitellmSettings;
use crate::coord_redis_boot::tests::live_reads::node::{INFO, answer_slots, redis_node};
use crate::coord_redis_boot::tests::support::{
    RecordingCaches, environment, live, params, settings, wait_for_health, warmed_usage_redis,
    wiring,
};

async fn rotated_health_pool(limit: u16) -> (JoinSet<()>, TcpListener, LiveSecrets, Arc<Rotation>) {
    let (tasks, port) = working_cluster().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let active = port.to_string();
    let stalled = listener.local_addr().unwrap().port().to_string();
    let normal = Some(active.as_str());
    let replies = [normal, normal, Some(stalled.as_str()), normal];
    let (secrets, reader) = rotation("BUFFER_PORT", &replies);
    let capacity = limit.to_string();
    let env = environment(&[
        ("REDIS_HOST", "127.0.0.1"),
        ("REDIS_PORT", "os.environ/BUFFER_PORT"),
        ("REDIS_SOCKET_TIMEOUT", "5"),
        ("REDIS_MAX_CONNECTIONS", &capacity),
    ]);
    *secrets.environment.lock().await = env;
    (tasks, listener, secrets, reader)
}

#[rstest]
#[case::one(1)]
#[case::spare(2)]
#[tokio::test]
async fn live_buffer_returns_while_rotated_health_ping_is_outstanding(#[case] limit: u16) {
    let (mut tasks, listener, secrets, reader) = rotated_health_pool(limit).await;
    let config = settings(r#"{"general_settings":{"use_redis_transaction_buffer":true}}"#);
    let wire = wiring();
    let build = buffer_redis(&config.general_settings, None, &wire, &secrets);
    let started = join(build, await_command(&listener, "PING"));
    let (result, held) = timeout(Duration::from_secs(2), started).await.unwrap();
    let cache = result.unwrap().unwrap();
    assert_eq!(cache.redis_major_version, 8);
    assert_eq!(reader.reads.lock().unwrap().len(), 4);
    let answer = answer_concurrent_pings(held, limit);
    let (pong, ()) = timeout(Duration::from_secs(2), join(cache.admin.ping(None), answer))
        .await
        .unwrap();
    assert!(pong.unwrap());
    wait_for_health(&cache).await;
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_fallback_attaches_during_stalled_health_ping() {
    let (mut tasks, listener, secrets, reader) = rotated_health_pool(2).await;
    let caches = RecordingCaches::default();
    let attach = UsageAttach {
        caches: caches.usage(),
        default_redis_ttl: None,
    };
    let config = CoordinationLitellmSettings::default();
    let wire = wiring();
    let fallback = init_env_fallback(&config, &wire, &secrets, &AdminPing, &attach);
    let serve = async {
        let held = await_command(&listener, "PING").await;
        answer_concurrent_pings(held, 2).await;
    };
    let (cache, ()) = timeout(Duration::from_secs(3), join(fallback, serve))
        .await
        .unwrap();
    let cache = cache.unwrap();
    wait_for_health(&cache).await;
    assert!(Arc::ptr_eq(&cache, &caches.spend.caches()[0]));
    assert_eq!(reader.reads.lock().unwrap().len(), 4);
    tasks.shutdown().await;
}

#[rstest]
#[case::one(1)]
#[case::spare(2)]
#[tokio::test]
async fn live_cluster_health_shares_command_capacity(#[case] limit: u16) {
    let (mut tasks, port) = working_cluster().await;
    let seed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let destination = seed.local_addr().unwrap().port();
    let bootstrap = seeds(destination);
    let active = seeds(port);
    let next = Some(bootstrap.as_str());
    let (secrets, reader) = rotation(
        REDIS_CLUSTER_NODES,
        &[None, Some(&active), None, next, next, next],
    );
    let config = params(&format!(
        r#"{{"host":"127.0.0.1","socket_timeout":5,"max_connections":{limit},"dynamic_startup_nodes":false}}"#
    ));
    let wire = wiring();
    let build = build_usage_redis(&config, &wire, &secrets);
    let serve = async {
        let mut connection = negotiated(&seed, None, None).await;
        advertise_primary(&mut connection, destination).await;
        answer_held_ping(&mut connection).await;
        let frame = connection.next().await.unwrap().unwrap();
        assert_eq!(from_redis_value::<Vec<String>>(frame).unwrap(), ["PING"]);
        connection
    };
    let (cache, held) = timeout(Duration::from_secs(2), join(build, serve))
        .await
        .unwrap();
    let cache = cache.unwrap();
    let answer = answer_concurrent_pings(held, limit);
    let (pong, ()) = timeout(Duration::from_secs(2), join(cache.admin.ping(None), answer))
        .await
        .unwrap();
    assert!(pong.unwrap());
    wait_for_health(&cache).await;
    assert_eq!(reader.reads.lock().unwrap().len(), 6);
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_fixed_seeds_share_in_flight_discovery() {
    let (mut tasks, port) = working_cluster().await;
    let seed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let destination = seed.local_addr().unwrap().port();
    let bootstrap = seeds(destination);
    let active = seeds(port);
    let next = Some(bootstrap.as_str());
    let (secrets, reader) = rotation(
        REDIS_CLUSTER_NODES,
        &[None, Some(&active), None, next, next, next],
    );
    let config = params(r#"{"host":"127.0.0.1","dynamic_startup_nodes":false}"#);
    let wire = wiring();
    let build = build_usage_redis(&config, &wire, &secrets);
    let discovery = async {
        let mut connection = negotiated(&seed, None, None).await;
        assert_eq!(
            next_cluster_command(&mut connection).await.unwrap(),
            ["CLUSTER", "SLOTS"]
        );
        connection
    };
    let (result, mut held) = timeout(Duration::from_secs(2), join(build, discovery))
        .await
        .unwrap();
    let cache = result.unwrap();
    let serve = async {
        let slots =
            format!("*1\r\n*3\r\n:0\r\n:16383\r\n*2\r\n$9\r\n127.0.0.1\r\n:{destination}\r\n");
        held.send(slots.into_bytes()).await.unwrap();
        answer_held_ping(&mut held).await;
        answer_held_ping(&mut held).await;
        answer_held_ping(&mut held).await;
    };
    let (pong, ()) = timeout(Duration::from_secs(2), join(cache.admin.ping(None), serve))
        .await
        .unwrap();
    assert!(pong.unwrap());
    wait_for_health(&cache).await;
    assert_eq!(reader.reads.lock().unwrap().len(), 6);
    tasks.shutdown().await;
}

async fn answer_concurrent_pings(mut held: Framed<TcpStream, ValueCodec>, limit: u16) {
    if limit == 1 {
        timeout(Duration::from_millis(100), held.next())
            .await
            .unwrap_err();
        held.send(b"+PONG\r\n".to_vec()).await.unwrap();
        answer_held_ping(&mut held).await;
    } else {
        answer_held_ping(&mut held).await;
        held.send(b"+PONG\r\n".to_vec()).await.unwrap();
    }
}

#[tokio::test]
async fn live_buffer_survives_a_stalled_ping_after_discovery() {
    let seed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = seed.local_addr().unwrap().port();
    let nodes = seeds(port);
    let secrets = live(environment(&[
        (REDIS_CLUSTER_NODES, &nodes),
        ("REDIS_SOCKET_TIMEOUT", "0.1"),
    ]));
    let config = settings(r#"{"general_settings":{"use_redis_transaction_buffer":true}}"#);
    let wire = wiring();
    let serve = async {
        let mut connection = negotiated(&seed, None, None).await;
        advertise_primary(&mut connection, port).await;
        answer_held_ping(&mut connection).await;
        let mut info = await_command(&seed, "INFO").await;
        info.send(INFO.to_vec()).await.unwrap();
        let frame = connection.next().await.unwrap().unwrap();
        assert_eq!(from_redis_value::<Vec<String>>(frame).unwrap(), ["PING"]);
        connection
    };
    let build = buffer_redis(&config.general_settings, None, &wire, &secrets);
    let (result, _stalled) = timeout(Duration::from_secs(5), join(build, serve))
        .await
        .unwrap();
    assert_eq!(result.unwrap().unwrap().redis_major_version, 8);
}

#[tokio::test]
async fn live_partial_slot_map_can_discover_a_primary_without_slot_zero() {
    let (mut tasks, port) = working_cluster().await;
    let seed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bootstrap = seeds(seed.local_addr().unwrap().port());
    let owner = seeds(port);
    let next = Some(owner.as_str());
    let (secrets, _reader) = rotation(
        REDIS_CLUSTER_NODES,
        &[None, Some(&bootstrap), None, next, next, next],
    );
    let slots = format!("*1\r\n*3\r\n:8192\r\n:16383\r\n*2\r\n$9\r\n127.0.0.1\r\n:{port}\r\n");
    let config = params(r#"{"host":"127.0.0.1"}"#);
    let wire = wiring();
    let build = build_usage_redis(&config, &wire, &secrets);
    let responding = repeat_slots(seed, slots, &mut tasks);
    let (result, ()) = timeout(Duration::from_secs(3), join(build, responding))
        .await
        .unwrap();
    assert_eq!(result.unwrap().redis_major_version, 8);
    tasks.shutdown().await;
}

async fn negotiated(
    listener: &TcpListener,
    proto: Option<u16>,
    password: Option<&str>,
) -> Framed<TcpStream, ValueCodec> {
    let (socket, _peer) = listener.accept().await.unwrap();
    let mut frames = Framed::new(socket, ValueCodec::default());
    if let Some(version) = proto {
        let frame = frames.next().await.unwrap().unwrap();
        let args = from_redis_value::<Vec<String>>(frame).unwrap();
        if let Some(secret) = password {
            assert_eq!(args, ["HELLO", "3", "AUTH", "default", secret]);
        } else {
            assert_eq!(args, ["HELLO", "3"]);
        }
        let response = format!("%1\r\n+proto\r\n:{version}\r\n");
        frames.send(response.into_bytes()).await.unwrap();
    }
    frames
}

#[rstest]
#[case::resp3("03", Some(3))]
#[case::first_nonempty("&protocol=%203%20&protocol=2", Some(3))]
#[case::resp2("02&protocol=3", None)]
#[case::driver_accepts_other_protocol("3", Some(2))]
#[tokio::test]
async fn live_cluster_url_negotiates_resp3_before_discovery(
    #[case] protocol: &str,
    #[case] proto: Option<u16>,
) {
    let (mut tasks, port) = working_cluster().await;
    let seed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = seed.local_addr().unwrap();
    let config = params(&format!(
        r#"{{"url":"redis://{endpoint}?protocol={protocol}"}}"#
    ));
    let active = seeds(port);
    let next = Some(active.as_str());
    let (secrets, _reader) = rotation(
        REDIS_CLUSTER_NODES,
        &[None, Some("[]"), None, next, next, next],
    );
    let wire = wiring();
    let serve = async {
        let owner = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let primary = owner.local_addr().unwrap().port();
        let mut frames = negotiated(&seed, proto, None).await;
        advertise_primary(&mut frames, primary).await;
        let mut cluster = negotiated(&owner, proto, None).await;
        tasks.spawn(async move {
            assert!(next_cluster_command(&mut cluster).await.is_none());
        });
        let mut probe = negotiated(&owner, proto, None).await;
        assert_eq!(next_cluster_command(&mut probe).await.unwrap(), ["INFO"]);
        probe.send(INFO.to_vec()).await.unwrap();
    };
    let build = warmed_usage_redis(&config, &wire, &secrets);
    let (cache, ()) = timeout(Duration::from_secs(3), join(build, serve))
        .await
        .unwrap();
    assert_eq!(cache.unwrap().redis_major_version, 8);
    tasks.shutdown().await;
}

#[rstest]
#[case::resp2(r#","protocol":2"#, None, None, None)]
#[case::resp3(r#","protocol":3"#, None, Some(3), None)]
#[case::omitted("", None, None, None)]
#[case::padded_environment("", Some("03"), None, None)]
#[case::unsupported(r#","protocol":4"#, None, None, None)]
#[case::authenticated_mismatch(
    r#","protocol":3,"password":"test-only""#,
    None,
    Some(2),
    Some("test-only")
)]
#[tokio::test]
async fn live_cluster_driver_uses_protocol_and_retry_limit(
    #[case] options: &str,
    #[case] env_protocol: Option<&str>,
    #[case] proto: Option<u16>,
    #[case] password: Option<&str>,
) {
    let seed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = seed.local_addr().unwrap().port();
    let nodes = seeds(port);
    let overrides = serde_json::from_str::<RedisOverrides>(&format!(
        r#"{{"startup_nodes":{nodes},"cluster_error_retry_attempts":2{options}}}"#
    ))
    .unwrap();
    let mut env = environment(&[]);
    if let Some(version) = env_protocol {
        env.insert("REDIS_PROTOCOL".to_owned(), version.to_owned());
    }
    let resolved = resolve_redis_kwargs(overrides, ClientKind::Async, &env).unwrap();
    let record = build_client(&resolved, ClientKind::Async).unwrap();
    let wire = wiring();
    let query = async {
        let client = wire.factory.open_async(&record, None).await.unwrap();
        let error = client
            .query::<String>(cmd("GET").arg("entry"))
            .await
            .unwrap_err();
        assert!(
            matches!(error, LiveClientError::Redis(source) if source.code() == Some("TRYAGAIN"))
        );
    };
    let serve = async {
        let mut connection = negotiated(&seed, proto, password).await;
        advertise_primary(&mut connection, port).await;
        answer_held_ping(&mut connection).await;
        reject_held_get(&mut connection).await;
        reject_held_get(&mut connection).await;
        reject_held_get(&mut connection).await;
    };
    timeout(Duration::from_secs(8), join(query, serve))
        .await
        .unwrap();
}

#[rstest]
#[case::primary(false, "primary")]
#[case::replica(true, "OK")]
#[tokio::test]
async fn live_cluster_routes_reads_with_topology_observation(
    #[case] read_from_replicas: bool,
    #[case] expected: &str,
) {
    let (mut tasks, port) = working_cluster().await;
    let replica = redis_node(&mut tasks, Duration::ZERO, Duration::ZERO).await;
    let seed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary = seed.local_addr().unwrap().port();
    let sync = seeds(port);
    let rotated = seeds(primary);
    let next = Some(rotated.as_str());
    let (secrets, _reader) = rotation(
        REDIS_CLUSTER_NODES,
        &[None, Some(&sync), None, next, next, next],
    );
    tasks.spawn(async move {
        let mut connection = negotiated(&seed, None, None).await;
        let args = next_cluster_command(&mut connection).await.unwrap();
        assert_eq!(args, ["CLUSTER", "SLOTS"]);
        let slots = format!("*1\r\n*4\r\n:0\r\n:16383\r\n*2\r\n$9\r\n127.0.0.1\r\n:{primary}\r\n*2\r\n$9\r\n127.0.0.1\r\n:{replica}\r\n");
        connection.send(slots.into_bytes()).await.unwrap();
        if let Some(command) = next_cluster_command(&mut connection).await {
            assert_eq!(command, ["GET", "entry"]);
            connection.send(b"+primary\r\n".to_vec()).await.unwrap();
        }
    });
    let config = params(&format!(
        r#"{{"host":"127.0.0.1","read_from_replicas":{read_from_replicas}}}"#
    ));
    let wire = wiring();
    let read = async {
        let cache = warmed_usage_redis(&config, &wire, &secrets).await.unwrap();
        let client = cache.transport.async_client().await.unwrap();
        assert_eq!(
            client
                .query::<String>(cmd("GET").arg("entry"))
                .await
                .unwrap(),
            expected
        );
    };
    timeout(Duration::from_secs(3), read).await.unwrap();
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_rotated_pubsub_reaches_the_advertised_owner() {
    let (mut tasks, port) = working_cluster().await;
    let seed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bootstrap = seeds(seed.local_addr().unwrap().port());
    let active = seeds(port);
    let next = Some(bootstrap.as_str());
    let (secrets, reader) = rotation(
        REDIS_CLUSTER_NODES,
        &[None, Some(&active), None, next, next, next],
    );
    let config = params(r#"{"host":"127.0.0.1","socket_timeout":0.5}"#);
    let slots = format!("*1\r\n*3\r\n:0\r\n:16383\r\n*2\r\n$9\r\n127.0.0.1\r\n:{port}\r\n");
    let serve = answer_slots(&seed, &slots);
    let publish = async {
        let cache = warmed_usage_redis(&config, &wiring(), &secrets)
            .await
            .unwrap();
        let client = cache.transport.pubsub_client().await.unwrap();
        assert_eq!(
            client.publish("channel", "message").await.unwrap(),
            i64::from(port)
        );
    };
    timeout(Duration::from_secs(3), join(serve, publish))
        .await
        .unwrap();
    assert_eq!(reader.reads.lock().unwrap().len(), 6);
    tasks.shutdown().await;
}

async fn advertise_primary(connection: &mut Framed<TcpStream, ValueCodec>, primary: u16) {
    let args = next_cluster_command(connection).await.unwrap();
    assert_eq!(args, ["CLUSTER", "SLOTS"]);
    let slots = format!("*1\r\n*3\r\n:0\r\n:16383\r\n*2\r\n$9\r\n127.0.0.1\r\n:{primary}\r\n");
    connection.send(slots.into_bytes()).await.unwrap();
}

async fn reject_held_get(connection: &mut Framed<TcpStream, ValueCodec>) {
    let args = next_cluster_command(connection).await.unwrap();
    assert_eq!(args, ["GET", "entry"]);
    connection
        .send(b"-TRYAGAIN later\r\n".to_vec())
        .await
        .unwrap();
}

async fn next_cluster_command(frames: &mut Framed<TcpStream, ValueCodec>) -> Option<Vec<String>> {
    while let Some(Ok(frame)) = frames.next().await {
        let args = from_redis_value::<Vec<String>>(frame).unwrap();
        let reply = match args[0].as_str() {
            "CLIENT" | "READONLY" => "+OK\r\n",
            "PING" => "+PONG\r\n",
            _ => return Some(args),
        };
        frames.send(reply.as_bytes().to_vec()).await.unwrap();
    }
    None
}
