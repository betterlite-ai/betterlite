use std::time::Duration;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::time::{sleep, timeout};

const LIMITS: &str = "x-ratelimit-remaining-requests: 9\r\nx-ratelimit-reset-requests: 1s\r\n";

// a test where no call comes waits out the whole accept window, so only a test that expects the call gives it a long one
pub(super) async fn provider(
    listener: TcpListener,
    reply: (u16, &str),
    delay: Duration,
    accept: Duration,
) -> String {
    let Ok(Ok((mut stream, _))) = timeout(accept, listener.accept()).await else {
        return String::new();
    };
    let mut received = Vec::new();
    while !received.ends_with(b"\r\n\r\n") {
        received.push(stream.read_u8().await.unwrap());
    }
    let mut body = vec![0_u8; 4096];
    let read = stream.read(&mut body).await.unwrap();
    sleep(delay).await;
    let (status, answer) = reply;
    let head = format!(
        "HTTP/1.1 {status} X\r\n{LIMITS}content-length: {}\r\n\r\n",
        answer.len()
    );
    let _written = stream.write_all(format!("{head}{answer}").as_bytes()).await;
    body.truncate(read);
    received.extend(body);
    String::from_utf8(received).unwrap()
}
