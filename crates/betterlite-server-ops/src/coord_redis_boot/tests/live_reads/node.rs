#![cfg(test)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use betterlite_redis::redis_client_reuse::transport::RedisTransport;
use futures_util::{SinkExt as _, StreamExt as _};
use redis::{ValueCodec, from_redis_value};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::sleep;
use tokio_util::codec::Framed;

pub(super) const COMMANDS: &str = "*1\r\n*6\r\n$4\r\nping\r\n:-1\r\n*0\r\n:0\r\n:0\r\n:0\r\n";
const INFO: &[u8] = b"$21\r\nredis_version:8.1.0\r\n\r\n";

pub(super) async fn await_command(
    listener: &TcpListener,
    expected: &str,
) -> Framed<TcpStream, ValueCodec> {
    let (socket, _peer) = listener.accept().await.unwrap();
    let mut connection = Framed::new(socket, ValueCodec::default());
    loop {
        let command = connection.next().await.unwrap().unwrap();
        let args = from_redis_value::<Vec<String>>(command).unwrap();
        if args[0] == expected {
            return connection;
        }
        assert_eq!(args[0], "CLIENT");
        connection.send(b"+OK\r\n".to_vec()).await.unwrap();
    }
}

pub(super) async fn stall_startup_pings(listener: &TcpListener) {
    let mut info = await_command(listener, "INFO").await;
    info.send(INFO.to_vec()).await.unwrap();
    let mut first = await_command(listener, "PING").await;
    let mut second = await_command(listener, "PING").await;
    assert!(first.next().await.is_none());
    assert!(second.next().await.is_none());
    let mut fallback = await_command(listener, "PING").await;
    fallback.send(b"+PONG\r\n".to_vec()).await.unwrap();
}

struct Session {
    frames: Framed<TcpStream, ValueCodec>,
    pings: Arc<AtomicUsize>,
    slots: String,
    info_delay: Duration,
    discovery: Duration,
}

pub(super) async fn redis_node(
    tasks: &mut JoinSet<()>,
    info_delay: Duration,
    discovery: Duration,
) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let slots = format!("*1\r\n*3\r\n:0\r\n:16383\r\n*2\r\n$9\r\n127.0.0.1\r\n:{port}\r\n");
    serve_node(tasks, listener, slots, info_delay, discovery);
    port
}

pub(super) async fn single_use_seed(
    tasks: &mut JoinSet<()>,
) -> (Arc<TcpListener>, Arc<AtomicUsize>) {
    let owner = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = owner.local_addr().unwrap().port();
    let pings = serve_node(
        tasks,
        owner,
        "-ERR discovery forbidden\r\n".to_owned(),
        Duration::ZERO,
        Duration::ZERO,
    );
    let seed = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let listener = Arc::clone(&seed);
    tasks.spawn(async move {
        let reply = format!("*1\r\n*3\r\n:0\r\n:16383\r\n*2\r\n$9\r\n127.0.0.1\r\n:{port}\r\n");
        answer_slots(&listener, &reply).await;
    });
    (seed, pings)
}

fn serve_node(
    tasks: &mut JoinSet<()>,
    listener: TcpListener,
    slots: String,
    info_delay: Duration,
    discovery: Duration,
) -> Arc<AtomicUsize> {
    let counter = Arc::<AtomicUsize>::default();
    let pings = Arc::clone(&counter);
    tasks.spawn(async move {
        let mut sessions = JoinSet::new();
        while let Ok((stream, _peer)) = listener.accept().await {
            let session = Session {
                frames: Framed::new(stream, ValueCodec::default()),
                slots: slots.clone(),
                pings: Arc::clone(&pings),
                info_delay,
                discovery,
            };
            sessions.spawn(session.serve());
        }
        sessions.shutdown().await;
    });
    counter
}

impl Session {
    async fn serve(mut self) {
        sleep(Duration::from_millis(10)).await;
        while let Some(Ok(frame)) = self.frames.next().await {
            let args = from_redis_value::<Vec<String>>(frame).unwrap();
            let published;
            let reply = match args[0].as_str() {
                "HELLO" => {
                    assert_eq!(args, ["HELLO", "3"]);
                    b"%1\r\n+proto\r\n:3\r\n".as_slice()
                }
                "COMMAND" => COMMANDS.as_bytes(),
                "PUBLISH" => {
                    let port = self.frames.get_ref().local_addr().unwrap().port();
                    published = format!(":{port}\r\n");
                    published.as_bytes()
                }
                "PING" => {
                    self.pings.fetch_add(1, Ordering::SeqCst);
                    sleep(self.discovery).await;
                    b"+PONG\r\n".as_slice()
                }
                "CLUSTER" => {
                    sleep(self.discovery).await;
                    self.discovery = Duration::ZERO;
                    self.slots.as_bytes()
                }
                "INFO" => {
                    sleep(self.info_delay).await;
                    INFO
                }
                _ => b"+OK\r\n",
            };
            if self.frames.send(reply.to_vec()).await.is_err() {
                break;
            }
        }
    }
}

pub(super) async fn fill_store(transport: &RedisTransport, prefix: &str, count: u16) {
    for index in 1..=count {
        let key = format!("{prefix}-{index}");
        let record = &transport.async_record;
        transport
            .store
            .get_or_open(&key, &transport.factory, record, None)
            .await
            .unwrap();
    }
}

pub(super) async fn answer_slots(listener: &TcpListener, reply: &str) {
    let mut session = await_command(listener, "PING").await;
    loop {
        session.send(b"+PONG\r\n".to_vec()).await.unwrap();
        let frame = session.next().await.unwrap().unwrap();
        let args = from_redis_value::<Vec<String>>(frame).unwrap();
        if args == ["PING"] {
            continue;
        }
        assert_eq!(args, ["CLUSTER", "SLOTS"]);
        break;
    }
    session.send(reply.as_bytes().to_vec()).await.unwrap();
}

pub(super) async fn repeat_slots(listener: TcpListener, slots: String, retries: &mut JoinSet<()>) {
    // redis-rs reconnects to its original seed when a command has no primary to route to.
    answer_slots(&listener, &slots).await;
    serve_node(retries, listener, slots, Duration::ZERO, Duration::ZERO);
}
