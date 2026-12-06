use std::collections::BTreeMap;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::time::timeout;
use tracing::Level;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::{MakeWriter, fmt};

pub(super) fn policy(environment: &[(&str, &str)]) -> Arc<ProxyPolicy> {
    let variables: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let resolved = ProxyPolicy::resolve(&ProxyTrust::default(), &variables).expect("policy");
    Arc::new(resolved)
}

#[derive(Clone, Default)]
pub(super) struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    pub(super) fn contents(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8(bytes.to_vec()).expect("the captured log lines are UTF-8")
    }
}

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for Captured {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

// every level is captured, so a debug or trace line that named a handshake header would show up too
pub(super) fn capture_logs() -> (Captured, DefaultGuard) {
    let buffer = Captured::default();
    let subscriber = fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(Level::TRACE)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}

// the test's own WebSocket client, so the 101 headers, the 403 answer and each frame stay visible
pub(super) struct RawClient {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

pub(super) struct UpgradeAnswer {
    pub(super) status: u16,
    headers: Vec<(String, String)>,
}

impl UpgradeAnswer {
    pub(super) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _value)| header == name)
            .map(|(_header, value)| value.as_str())
    }
}

impl RawClient {
    pub(super) async fn upgrade(
        address: SocketAddr,
        target: &str,
        extra: &[(&str, &str)],
    ) -> (Self, UpgradeAnswer) {
        let stream = TcpStream::connect(address).await.expect("connect");
        let (read_half, mut write_half) = stream.into_split();
        let extra_head = extra
            .iter()
            .map(|(name, value)| format!("{name}: {value}\r\n"))
            .collect::<Vec<String>>()
            .concat();
        let request = format!(
            "GET {target} HTTP/1.1\r\nhost: {address}\r\nconnection: Upgrade\r\nupgrade: websocket\r\nsec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\nsec-websocket-version: 13\r\n{extra_head}\r\n"
        );
        write_half
            .write_all(request.as_bytes())
            .await
            .expect("request");
        let mut reader = BufReader::new(read_half);
        let mut status_line = String::new();
        reader
            .read_line(&mut status_line)
            .await
            .expect("status line");
        let status = status_line
            .split_whitespace()
            .nth(1)
            .expect("status code")
            .parse::<u16>()
            .expect("status number");
        let headers = read_headers(&mut reader).await;
        (
            Self {
                reader,
                writer: write_half,
            },
            UpgradeAnswer { status, headers },
        )
    }

    pub(super) async fn send_text(&mut self, text: &str) {
        self.write_frame(0x1, text.as_bytes()).await;
    }

    pub(super) async fn send_binary(&mut self, payload: &[u8]) {
        self.write_frame(0x2, payload).await;
    }

    pub(super) async fn send_ping(&mut self, payload: &[u8]) {
        self.write_frame(0x9, payload).await;
    }

    pub(super) async fn send_pong(&mut self, payload: &[u8]) {
        self.write_frame(0xA, payload).await;
    }

    pub(super) async fn send_close(&mut self, code: u16, reason: &str) {
        let mut payload = code.to_be_bytes().to_vec();
        payload.extend_from_slice(reason.as_bytes());
        self.write_frame(0x8, &payload).await;
    }

    async fn write_frame(&mut self, opcode: u8, payload: &[u8]) {
        let mask = [0x37_u8, 0xfa, 0x21, 0x3d];
        let mut frame = Vec::with_capacity(payload.len().saturating_add(14));
        frame.push(0x80_u8 | opcode);
        match payload.len() {
            0..=125 => frame.push(0x80_u8 | u8::try_from(payload.len()).expect("short frame")),
            126..=0xffff => {
                frame.push(0x80_u8 | 0x7e);
                frame.extend_from_slice(
                    &u16::try_from(payload.len())
                        .expect("medium frame")
                        .to_be_bytes(),
                );
            }
            _ => {
                frame.push(0x80_u8 | 127);
                frame.extend_from_slice(
                    &u64::try_from(payload.len())
                        .expect("long frame")
                        .to_be_bytes(),
                );
            }
        }
        frame.extend_from_slice(&mask);
        let masked: Vec<u8> = payload
            .iter()
            .enumerate()
            .map(|(index, byte)| *byte ^ mask[index & 3])
            .collect();
        frame.extend_from_slice(&masked);
        self.writer.write_all(&frame).await.expect("frame");
    }

    pub(super) async fn read_frame(&mut self) -> (u8, Vec<u8>) {
        let mut head = [0_u8; 2];
        self.reader.read_exact(&mut head).await.expect("frame head");
        let opcode = head[0] & 0x0f;
        let masked = head[1] & 0x80 != 0;
        let length = match head[1] & 0x7f {
            126 => {
                let mut bytes = [0_u8; 2];
                self.reader
                    .read_exact(&mut bytes)
                    .await
                    .expect("frame length");
                usize::from(u16::from_be_bytes(bytes))
            }
            127 => {
                let mut bytes = [0_u8; 8];
                self.reader
                    .read_exact(&mut bytes)
                    .await
                    .expect("frame length");
                usize::try_from(u64::from_be_bytes(bytes)).expect("frame length fits")
            }
            short => usize::from(short),
        };
        let mut mask = [0_u8; 4];
        if masked {
            self.reader.read_exact(&mut mask).await.expect("frame mask");
        }
        let mut payload = vec![0_u8; length];
        self.reader
            .read_exact(&mut payload)
            .await
            .expect("frame payload");
        if masked {
            for (index, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[index & 3];
            }
        }
        (opcode, payload)
    }

    // the next frame that isn't a pong, and bounded so a dropped frame fails the test instead of hanging it
    pub(super) async fn read_data(&mut self) -> (u8, Vec<u8>) {
        timeout(Duration::from_secs(5), self.read_next_data())
            .await
            .expect("the server sends a frame")
    }

    async fn read_next_data(&mut self) -> (u8, Vec<u8>) {
        loop {
            let frame = self.read_frame().await;
            if frame.0 != 0xA {
                return frame;
            }
        }
    }
}

async fn read_headers(reader: &mut BufReader<OwnedReadHalf>) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("header line");
        if line == "\r\n" || line.is_empty() {
            return headers;
        }
        let (name, value) = line.split_once(':').expect("header pair");
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
    }
}
