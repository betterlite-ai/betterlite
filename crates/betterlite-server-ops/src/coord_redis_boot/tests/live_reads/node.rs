#![cfg(test)]

use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use redis::{ValueCodec, from_redis_value};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::sleep;
use tokio_util::codec::Framed;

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
    tasks.spawn(async move {
        let mut sessions = JoinSet::new();
        while let Ok((stream, _peer)) = listener.accept().await {
            let session = Session {
                frames: Framed::new(stream, ValueCodec::default()),
                slots: format!("*1\r\n*3\r\n:0\r\n:16383\r\n*2\r\n$9\r\n127.0.0.1\r\n:{port}\r\n"),
                info_delay,
                discovery,
            };
            sessions.spawn(session.serve());
        }
        sessions.shutdown().await;
    });
    port
}

impl Session {
    async fn serve(mut self) {
        sleep(Duration::from_millis(10)).await;
        while let Some(Ok(frame)) = self.frames.next().await {
            let args = from_redis_value::<Vec<String>>(frame).unwrap();
            let reply = match args[0].as_str() {
                "PING" => {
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
