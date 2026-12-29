#![cfg(test)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use betterlite_redis::redis_live_client::Discovery;
use betterlite_redis_fixture::server::RedisFixture;
use futures_util::future::join;
use futures_util::{SinkExt as _, StreamExt as _};
use redis::aio::ConnectionLike as _;
use redis::cluster_async::Connect as _;
use redis::{AsyncConnectionConfig, ValueCodec, from_redis_value, pipe};
use rstest::rstest;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_util::codec::Framed;

use super::{await_command, repeat_slots, rotation, seeds, working_cluster};
use crate::coord_redis_boot::build::{REDIS_CLUSTER_NODES, build_usage_redis};
use crate::coord_redis_boot::error::CoordRedisError;
use crate::coord_redis_boot::init::buffer_redis;
use crate::coord_redis_boot::tests::live_reads::node::{COMMANDS, answer_slots};
use crate::coord_redis_boot::tests::support::{
    environment, params, settings, warmed_usage_redis, wiring,
};

struct Owner {
    commands: AtomicUsize,
    health: AtomicUsize,
    extra_pings: AtomicUsize,
    command_reply: &'static str,
    version: u8,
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
                "PING" if connected => {
                    self.extra_pings.fetch_add(1, Ordering::SeqCst);
                    let _closed = frames.next().await;
                    return;
                }
                "PING" => {
                    connected = true;
                    self.health.fetch_add(1, Ordering::SeqCst);
                    "+PONG\r\n".to_owned()
                }
                "COMMAND" => {
                    self.commands.fetch_add(1, Ordering::SeqCst);
                    self.command_reply.to_owned()
                }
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
    upper_first: bool,
) -> (String, Arc<Owner>, Arc<Owner>) {
    let left = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let right = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut listeners = [left, right];
    listeners.sort_by_key(|listener| listener.local_addr().unwrap().to_string());
    let [low, high] = listeners;
    let first = high.local_addr().unwrap().port();
    let second = low.local_addr().unwrap().port();
    let denial = "-NOPERM COMMAND denied\r\n";
    let default = Arc::new(Owner {
        commands: AtomicUsize::new(0),
        health: AtomicUsize::new(0),
        extra_pings: AtomicUsize::new(0),
        command_reply,
        version: 8,
    });
    let other = Arc::new(Owner {
        commands: AtomicUsize::new(0),
        health: AtomicUsize::new(0),
        extra_pings: AtomicUsize::new(0),
        command_reply: denial,
        version: 6,
    });
    default.listen(high, tasks);
    other.listen(low, tasks);
    let lower = ":0\r\n:8191";
    let upper = ":8192\r\n:16383";
    let (first_range, second_range) = if upper_first {
        (upper, lower)
    } else {
        (lower, upper)
    };
    let slots = format!(
        "*2\r\n*3\r\n{first_range}\r\n*2\r\n$9\r\n127.0.0.1\r\n:{first}\r\n*3\r\n{second_range}\r\n*2\r\n$9\r\n127.0.0.1\r\n:{second}\r\n"
    );
    (slots, default, other)
}

#[rstest]
#[case::denied("-NOPERM COMMAND denied\r\n", true, 0)]
#[case::malformed("+OK\r\n", true, 0)]
#[case::short_row("*1\r\n*1\r\n+ping\r\n", true, 0)]
#[case::permitted(COMMANDS, false, 0)]
#[case::upper_range_first(COMMANDS, false, 8192)]
#[tokio::test]
async fn live_discovery_checks_command_on_the_first_primary(
    #[case] reply: &'static str,
    #[case] denied: bool,
    #[case] first_start: u16,
) {
    let (mut tasks, port) = working_cluster().await;
    let (slots, first, other) = owners(&mut tasks, reply, first_start == 8192).await;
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

#[tokio::test]
async fn live_rotated_async_cluster_requires_command() {
    let (mut tasks, port) = working_cluster().await;
    let (slots, first, _other) = owners(&mut tasks, "-NOPERM COMMAND denied\r\n", false).await;
    let seed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bootstrap = seeds(seed.local_addr().unwrap().port());
    let active = seeds(port);
    let next = Some(bootstrap.as_str());
    let (secrets, reader) = rotation(
        REDIS_CLUSTER_NODES,
        &[None, Some(&active), None, next, next, next],
    );
    let config = params(r#"{"host":"127.0.0.1","socket_timeout":0.5}"#);
    let wire = wiring();
    let probe = async {
        let cache = warmed_usage_redis(&config, &wire, &secrets).await.unwrap();
        assert_eq!(cache.redis_major_version, 8);
        assert_eq!(first.commands.load(Ordering::SeqCst), 1);
        cache.admin.ping(None).await.unwrap_err();
        assert_eq!(first.commands.load(Ordering::SeqCst), 2);
    };
    let serve = async {
        answer_slots(&seed, &slots).await;
        answer_slots(&seed, &slots).await;
    };
    timeout(Duration::from_secs(3), join(probe, serve))
        .await
        .unwrap();
    assert_eq!(reader.reads.lock().unwrap().len(), 6);
    tasks.shutdown().await;
}
