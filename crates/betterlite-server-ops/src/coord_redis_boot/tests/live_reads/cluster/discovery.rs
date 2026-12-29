#![cfg(test)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use betterlite_config::sections::settings::JsonValue;
use betterlite_redis::redis_live_client::Discovery;
use betterlite_redis_fixture::server::RedisFixture;
use futures_util::future::join;
use futures_util::{FutureExt as _, SinkExt as _, StreamExt as _};
use redis::aio::ConnectionLike as _;
use redis::cluster_async::Connect as _;
use redis::{AsyncConnectionConfig, ValueCodec, from_redis_value, pipe};
use rstest::rstest;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_util::codec::Framed;

use super::{
    ClientKind, await_command, repeat_slots, rotating_pool, rotation, seeds, working_cluster,
};
use crate::coord_redis_boot::build::{REDIS_CLUSTER_NODES, build_usage_redis};
use crate::coord_redis_boot::error::CoordRedisError;
use crate::coord_redis_boot::init::buffer_redis;
use crate::coord_redis_boot::tests::live_reads::node::{COMMANDS, answer_slots};
use crate::coord_redis_boot::tests::support::{
    environment, params, settings, wait_for_health, warmed_usage_redis, wiring,
};

struct Owner {
    commands: AtomicUsize,
    health: AtomicUsize,
    extra_pings: AtomicUsize,
    command_reply: &'static str,
    version: u8,
    synchronous: bool,
}

#[tokio::test]
async fn live_discovery_preserves_node_database_and_pipeline_replies() {
    let server = RedisFixture::start().await.unwrap();
    let url = format!("{}?db=2", server.as_ref());
    let mut node = Discovery::connect_with_config(url, AsyncConnectionConfig::new())
        .await
        .unwrap();
    assert_eq!(node.get_db(), 2);
    let mut commands = pipe();
    commands.cmd("PING").cmd("ECHO").arg("second");
    let replies: Vec<String> = commands.query_async(&mut node).await.unwrap();
    assert_eq!(replies, ["PONG", "second"]);
}

impl Owner {
    async fn session(&self, stream: TcpStream) {
        let mut frames = Framed::new(stream, ValueCodec::default());
        let mut connected = false;
        while let Some(Ok(frame)) = frames.next().await {
            let args = from_redis_value::<Vec<String>>(frame).unwrap();
            let reply = match args[0].as_str() {
                "CLIENT" => "+OK\r\n".to_owned(),
                "PING" if connected && self.synchronous => {
                    self.extra_pings.fetch_add(1, Ordering::SeqCst);
                    let _closed = frames.next().await;
                    return;
                }
                "PING" => {
                    connected = true;
                    self.health.fetch_add(1, Ordering::SeqCst);
                    "+PONG\r\n".to_owned()
                }
                "COMMAND" => match self.commands.fetch_add(1, Ordering::SeqCst) {
                    0 => self.command_reply.to_owned(),
                    _ => COMMANDS.to_owned(),
                },
                "INFO" => format!("$21\r\nredis_version:{}.1.0\r\n\r\n", self.version),
                _ => "-ERR unexpected command\r\n".to_owned(),
            };
            if frames.send(reply.into_bytes()).await.is_err() {
                return;
            }
        }
    }

    fn listen(self: &Arc<Self>, listener: TcpListener, tasks: &mut JoinSet<()>) {
        let owner = Arc::clone(self);
        tasks.spawn(async move {
            let mut sessions = JoinSet::new();
            while let Ok((socket, _peer)) = listener.accept().await {
                let serving = Arc::clone(&owner);
                sessions.spawn(async move {
                    serving.session(socket).await;
                });
            }
            sessions.shutdown().await;
        });
    }
}

async fn owners(
    tasks: &mut JoinSet<()>,
    command_reply: &'static str,
    first_start: u16,
    lower_address_first: bool,
    kind: ClientKind,
) -> (String, Arc<Owner>, Arc<Owner>) {
    let left = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let right = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut listeners = [left, right];
    listeners.sort_by_key(|listener| listener.local_addr().unwrap().to_string());
    if lower_address_first {
        listeners.reverse();
    }
    let [secondary, primary] = listeners;
    let first = primary.local_addr().unwrap().port();
    let second = secondary.local_addr().unwrap().port();
    let default = Arc::new(Owner {
        commands: AtomicUsize::new(0),
        health: AtomicUsize::new(0),
        extra_pings: AtomicUsize::new(0),
        command_reply,
        version: 8,
        synchronous: kind == ClientKind::Sync,
    });
    let other = Arc::new(Owner {
        commands: AtomicUsize::new(0),
        health: AtomicUsize::new(0),
        extra_pings: AtomicUsize::new(0),
        command_reply: "-NOPERM COMMAND denied\r\n",
        version: 6,
        synchronous: kind == ClientKind::Sync,
    });
    default.listen(primary, tasks);
    other.listen(secondary, tasks);
    let mut ranges = [":0\r\n:8191", ":8192\r\n:16383"];
    if first_start == 0x2000 {
        ranges.reverse();
    }
    let [first_range, second_range] = ranges;
    let slots = format!(
        "*2\r\n*3\r\n{first_range}\r\n*2\r\n$9\r\n127.0.0.1\r\n:{first}\r\n*3\r\n{second_range}\r\n*2\r\n$9\r\n127.0.0.1\r\n:{second}\r\n"
    );
    (slots, default, other)
}

#[rstest]
#[case::denied("-NOPERM COMMAND denied\r\n", true, 0)]
#[case::malformed("+OK\r\n", true, 0)]
#[case::short_row("*1\r\n*1\r\n+ping\r\n", true, 0)]
#[case::acl("*1\r\n*7\r\n+ping\r\n:-1\r\n*0\r\n:0\r\n:0\r\n:0\r\n*0\r\n", false, 0)]
#[case::invalid_acl("*1\r\n*7\r\n+ping\r\n:-1\r\n*0\r\n:0\r\n:0\r\n:0\r\n:0\r\n", true, 0)]
#[case::eight(
    "*1\r\n*8\r\n+ping\r\n:-1\r\n*0\r\n:0\r\n:0\r\n:0\r\n*0\r\n*0\r\n",
    true,
    0
)]
#[case::nine(
    "*1\r\n*9\r\n+ping\r\n:-1\r\n*0\r\n:0\r\n:0\r\n:0\r\n*0\r\n*0\r\n*0\r\n",
    true,
    0
)]
#[case::extended(
    "*1\r\n*10\r\n+ping\r\n:-1\r\n*0\r\n:0\r\n:0\r\n:0\r\n*0\r\n*0\r\n*0\r\n*0\r\n",
    false,
    0
)]
#[case::permitted(COMMANDS, false, 0)]
#[case::upper_range_first(COMMANDS, false, 0x2000)]
#[tokio::test]
async fn live_discovery_checks_command_on_the_first_primary(
    #[case] reply: &'static str,
    #[case] denied: bool,
    #[case] first_start: u16,
) {
    let (mut tasks, port) = working_cluster().await;
    let (slots, first, other) =
        owners(&mut tasks, reply, first_start, false, ClientKind::Sync).await;
    let seed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bootstrap = seeds(seed.local_addr().unwrap().port());
    let rotated = seeds(port);
    let next = Some(rotated.as_str());
    let (secrets, reader) = rotation(
        REDIS_CLUSTER_NODES,
        &[None, Some(&bootstrap), None, next, next, next],
    );
    let config = params(r#"{"host":"127.0.0.1","socket_timeout":0.5}"#);
    let wire = wiring();
    let build = build_usage_redis(&config, &wire, &secrets);
    let serving = answer_slots(&seed, &slots);
    let both = join(build, serving);
    let (result, ()) = timeout(Duration::from_secs(3), both).await.unwrap();
    assert_eq!(first.commands.load(Ordering::SeqCst), 1);
    assert_eq!(other.commands.load(Ordering::SeqCst), 0);
    assert_eq!(first.extra_pings.load(Ordering::SeqCst), 0);
    assert_eq!(other.extra_pings.load(Ordering::SeqCst), 0);
    if denied {
        assert!(matches!(result, Err(CoordRedisError::Build(_))));
        assert_eq!(reader.reads.lock().unwrap().len(), 3);
    } else {
        let cache = result.unwrap();
        assert_eq!(cache.redis_major_version, 8);
        assert_eq!(first.health.load(Ordering::SeqCst), 2);
        assert_eq!(other.health.load(Ordering::SeqCst), 1);
    }
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_buffer_returns_while_rotated_health_ping_is_outstanding() {
    let (mut tasks, port) = working_cluster().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let live = port.to_string();
    let stalled = listener.local_addr().unwrap().port().to_string();
    let normal = Some(live.as_str());
    let replies = [normal, normal, Some(stalled.as_str()), normal];
    let (secrets, reader) = rotation("BUFFER_PORT", &replies);
    let env = environment(&[
        ("REDIS_HOST", "127.0.0.1"),
        ("REDIS_PORT", "os.environ/BUFFER_PORT"),
        ("REDIS_SOCKET_TIMEOUT", "5"),
    ]);
    *secrets.environment.lock().await = env;
    let config = settings(r#"{"general_settings":{"use_redis_transaction_buffer":true}}"#);
    let wire = wiring();
    let build = buffer_redis(&config.general_settings, None, &wire, &secrets);
    let started = join(build, await_command(&listener, "PING"));
    let (result, mut held) = timeout(Duration::from_secs(2), started).await.unwrap();
    let cache = result.unwrap().unwrap();
    assert_eq!(cache.redis_major_version, 8);
    assert_eq!(reader.reads.lock().unwrap().len(), replies.len());
    let separate = async {
        let mut explicit = await_command(&listener, "PING").await;
        explicit.send(b"+PONG\r\n".to_vec()).await.unwrap();
    };
    let probe = join(cache.admin.ping(None), separate);
    let (pong, ()) = timeout(Duration::from_secs(2), probe).await.unwrap();
    assert!(pong.unwrap());
    assert_eq!(reader.reads.lock().unwrap().len(), replies.len());
    held.send(b"+PONG\r\n".to_vec()).await.unwrap();
    tasks.shutdown().await;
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

#[rstest]
#[case::first_primary(COMMANDS, 0x2000, false, None, 1)]
#[case::lower_first(COMMANDS, 0, true, None, 1)]
#[case::upper_retry("-NOPERM COMMAND denied\r\n", 0x2000, true, None, 2)]
#[case::retry("-NOPERM COMMAND denied\r\n", 0, false, None, 2)]
#[case::dynamic("-NOPERM COMMAND denied\r\n", 0, false, Some(true), 2)]
#[case::fixed_seeds("-NOPERM COMMAND denied\r\n", 0, false, Some(false), 2)]
#[tokio::test]
async fn live_rotated_async_cluster_requires_command(
    #[case] initial: &'static str,
    #[case] first_start: u16,
    #[case] lower_address_first: bool,
    #[case] dynamic: Option<bool>,
    #[case] attempts: usize,
) {
    let (mut tasks, port) = working_cluster().await;
    let (slots, first, other) = owners(
        &mut tasks,
        initial,
        first_start,
        lower_address_first,
        ClientKind::Async,
    )
    .await;
    let seed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bootstrap = seeds(seed.local_addr().unwrap().port());
    let active = seeds(port);
    let next = Some(bootstrap.as_str());
    let (secrets, reader) = rotation(
        REDIS_CLUSTER_NODES,
        &[None, Some(&active), None, next, next, next],
    );
    let mut config = params(r#"{"host":"127.0.0.1","socket_timeout":0.5}"#);
    if let Some(value) = dynamic {
        config
            .extra
            .insert("dynamic_startup_nodes".to_owned(), JsonValue::Bool(value));
    }
    let wire = wiring();
    let probe = async {
        let cache = warmed_usage_redis(&config, &wire, &secrets).await.unwrap();
        assert_eq!(cache.redis_major_version, 8);
        assert_eq!(first.commands.load(Ordering::SeqCst), 1);
        assert_eq!(
            first.health.load(Ordering::SeqCst),
            if attempts == 1 { 2 } else { 1 }
        );
        assert!(cache.admin.ping(None).await.unwrap());
        assert_eq!(first.commands.load(Ordering::SeqCst), attempts);
        assert_eq!(other.commands.load(Ordering::SeqCst), 0);
        assert!(seed.accept().now_or_never().is_none());
    };
    let serve = async {
        answer_slots(&seed, &slots).await;
        if dynamic == Some(false) {
            answer_slots(&seed, &slots).await;
        }
    };
    timeout(Duration::from_secs(3), join(probe, serve))
        .await
        .unwrap();
    assert_eq!(reader.reads.lock().unwrap().len(), 6);
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_warm_health_ping_does_not_block_an_explicit_ping() {
    let (mut tasks, listener, secrets, reader) = rotating_pool().await;
    let wire = wiring();
    let config = params(r#"{"host":"127.0.0.1"}"#);
    let serve = async {
        let mut held = await_command(&listener, "PING").await;
        held.send(b"+PONG\r\n".to_vec()).await.unwrap();
        let frame = held.next().await.unwrap().unwrap();
        assert_eq!(from_redis_value::<Vec<String>>(frame).unwrap(), ["PING"]);
        held
    };
    let build = async {
        let _first = warmed_usage_redis(&config, &wire, &secrets).await.unwrap();
        build_usage_redis(&config, &wire, &secrets).await.unwrap()
    };
    let (cache, mut held) = timeout(Duration::from_secs(2), join(build, serve))
        .await
        .unwrap();
    let separate = async {
        let mut explicit = await_command(&listener, "PING").await;
        explicit.send(b"+PONG\r\n".to_vec()).await.unwrap();
    };
    let probe = join(cache.admin.ping(None), separate);
    let (pong, ()) = timeout(Duration::from_secs(2), probe).await.unwrap();
    assert!(pong.unwrap());
    assert_eq!(reader.reads.lock().unwrap().len(), 6);
    held.send(b"+PONG\r\n".to_vec()).await.unwrap();
    wait_for_health(&cache).await;
    tasks.shutdown().await;
}

async fn negotiated(listener: &TcpListener, hello: bool) -> Framed<TcpStream, ValueCodec> {
    let (socket, _peer) = listener.accept().await.unwrap();
    let mut frames = Framed::new(socket, ValueCodec::default());
    if hello {
        let frame = frames.next().await.unwrap().unwrap();
        assert_eq!(
            from_redis_value::<Vec<String>>(frame).unwrap(),
            ["HELLO", "3"]
        );
        frames
            .send(b"%1\r\n+proto\r\n:3\r\n".to_vec())
            .await
            .unwrap();
    }
    frames
}

async fn answer_probe(listener: &TcpListener, hello: bool, expected: &str, reply: &[u8]) {
    let mut frames = negotiated(listener, hello).await;
    loop {
        let frame = frames.next().await.unwrap().unwrap();
        let args = from_redis_value::<Vec<String>>(frame).unwrap();
        if args[0] != "CLIENT" {
            assert_eq!(args[0], expected);
            frames.send(reply.to_vec()).await.unwrap();
            return;
        }
        frames.send(b"+OK\r\n".to_vec()).await.unwrap();
    }
}

#[rstest]
#[case::resp3("03", true)]
#[case::first_nonempty("&protocol=%203%20&protocol=2", true)]
#[case::resp2("02&protocol=3", false)]
#[tokio::test]
async fn live_cluster_url_negotiates_resp3_before_discovery(
    #[case] protocol: &str,
    #[case] hello: bool,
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
        let mut frames = negotiated(&seed, hello).await;
        let slots = format!("*1\r\n*3\r\n:0\r\n:16383\r\n*2\r\n$9\r\n127.0.0.1\r\n:{primary}\r\n");
        respond_to_discovery(&mut frames, &slots, "CLUSTER").await;
        let mut cluster = negotiated(&owner, hello).await;
        respond_to_discovery(&mut cluster, &slots, "COMMAND").await;
        cluster.send(COMMANDS.as_bytes().to_vec()).await.unwrap();
        let info = b"$21\r\nredis_version:8.1.0\r\n\r\n";
        answer_probe(&owner, hello, "INFO", info).await;
        answer_probe(&owner, hello, "PING", b"+PONG\r\n").await;
    };
    let build = warmed_usage_redis(&config, &wire, &secrets);
    let (cache, ()) = timeout(Duration::from_secs(3), join(build, serve))
        .await
        .unwrap();
    assert_eq!(cache.unwrap().redis_major_version, 8);
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_rotated_pubsub_does_not_require_command() {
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
    let config = params(r#"{"host":"127.0.0.1","socket_timeout":0.5}"#);
    let serve = async {
        let slots =
            format!("*1\r\n*3\r\n:0\r\n:16383\r\n*2\r\n$9\r\n127.0.0.1\r\n:{destination}\r\n");
        let (stream, _peer) = seed.accept().await.unwrap();
        let mut frames = Framed::new(stream, ValueCodec::default());
        respond_to_discovery(&mut frames, &slots, "COMMAND").await;
        frames
            .send(b"-NOPERM COMMAND denied\r\n".to_vec())
            .await
            .unwrap();
        let mut publish = await_command(&seed, "PUBLISH").await;
        publish.send(b":8\r\n".to_vec()).await.unwrap();
    };
    let publish = async {
        let cache = warmed_usage_redis(&config, &wiring(), &secrets)
            .await
            .unwrap();
        let client = cache.transport.pubsub_client().await.unwrap();
        assert_eq!(client.publish("channel", "message").await.unwrap(), 8);
    };
    timeout(Duration::from_secs(3), join(serve, publish))
        .await
        .unwrap();
    assert_eq!(reader.reads.lock().unwrap().len(), 6);
    tasks.shutdown().await;
}

async fn respond_to_discovery(frames: &mut Framed<TcpStream, ValueCodec>, slots: &str, last: &str) {
    loop {
        let frame = frames.next().await.unwrap().unwrap();
        let args = from_redis_value::<Vec<String>>(frame).unwrap();
        let reply = match args[0].as_str() {
            "PING" => "+PONG\r\n",
            "CLIENT" => "+OK\r\n",
            "CLUSTER" => slots,
            "COMMAND" => return,
            _ => panic!("unexpected command"),
        };
        frames.send(reply.as_bytes().to_vec()).await.unwrap();
        if args[0] == last {
            return;
        }
    }
}

#[tokio::test]
async fn live_cluster_health_ping_does_not_block_an_explicit_ping() {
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
    let config = params(r#"{"host":"127.0.0.1","socket_timeout":5}"#);
    let wire = wiring();
    let build = build_usage_redis(&config, &wire, &secrets);
    let serve = async {
        let slots =
            format!("*1\r\n*3\r\n:0\r\n:16383\r\n*2\r\n$9\r\n127.0.0.1\r\n:{destination}\r\n");
        let (stream, _peer) = seed.accept().await.unwrap();
        let mut frames = Framed::new(stream, ValueCodec::default());
        respond_to_discovery(&mut frames, &slots, "COMMAND").await;
        frames.send(COMMANDS.as_bytes().to_vec()).await.unwrap();
        let held = await_command(&seed, "PING").await;
        (frames, held)
    };
    let (result, (mut explicit, mut held)) = timeout(Duration::from_secs(2), join(build, serve))
        .await
        .unwrap();
    let cache = result.unwrap();
    let probe = join(
        cache.admin.ping(None),
        super::answer_held_ping(&mut explicit),
    );
    let (pong, ()) = timeout(Duration::from_secs(2), probe).await.unwrap();
    assert!(pong.unwrap());
    assert_eq!(reader.reads.lock().unwrap().len(), 6);
    held.send(b"+PONG\r\n".to_vec()).await.unwrap();
    wait_for_health(&cache).await;
    tasks.shutdown().await;
}
