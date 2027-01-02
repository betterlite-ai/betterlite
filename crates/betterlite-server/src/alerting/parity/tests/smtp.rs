use std::mem;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use mail_parser::MessageParser;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;

const MAILBOX_WAIT: Duration = Duration::from_secs(5_u64);
// one conversation may not outlast the adapter's own SMTP_TIMEOUT by much, nor read more than a small message
const CONVERSATION_WAIT: Duration = Duration::from_secs(10_u64);
const MAX_CONVERSATION_BYTES: u64 = 0x0004_0000_u64;
const MAX_TRANSCRIPT_LINES: usize = 4_096_usize;

// a local SMTP peer that accepts every command and keeps each line it reads
pub(super) struct Mailbox {
    pub(super) port: u16,
    transcript: Arc<Mutex<Vec<String>>>,
    server: JoinHandle<()>,
    tasks: TaskTracker,
}

impl Mailbox {
    pub(super) async fn open() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let transcript = Arc::new(Mutex::new(Vec::new()));
        let tasks = TaskTracker::new();
        let server = tasks.spawn(serve_mail(listener, Arc::clone(&transcript)));
        Self {
            port,
            transcript,
            server,
            tasks,
        }
    }

    // the route awaits the send, so the transcript is complete once the response is read
    pub(super) async fn finish(self) -> Vec<String> {
        let Self {
            transcript,
            server,
            tasks,
            ..
        } = self;
        server.abort();
        assert!(tasks.close());
        timeout(MAILBOX_WAIT, tasks.wait()).await.unwrap();
        mem::take(&mut *transcript.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

async fn serve_mail(listener: TcpListener, transcript: Arc<Mutex<Vec<String>>>) {
    while let Ok((stream, _peer)) = listener.accept().await {
        let bounded = timeout(CONVERSATION_WAIT, converse(stream, &transcript)).await;
        if bounded.is_err() {
            break;
        }
    }
}

// the message body runs from DATA to the lone dot, and QUIT ends the session
async fn converse(stream: TcpStream, transcript: &Mutex<Vec<String>>) {
    let (reader, mut writer) = stream.into_split();
    if writer.write_all(b"220 parity.test SMTP\r\n").await.is_err() {
        return;
    }
    let mut lines = BufReader::new(reader.take(MAX_CONVERSATION_BYTES)).lines();
    let mut in_message = false;
    while let Ok(Some(line)) = lines.next_line().await {
        {
            let mut kept = transcript.lock().unwrap_or_else(PoisonError::into_inner);
            if kept.len() >= MAX_TRANSCRIPT_LINES {
                break;
            }
            kept.push(line.clone());
        }
        let reply: &[u8] = match (in_message, line.as_str()) {
            (true, ".") => {
                in_message = false;
                b"250 queued\r\n"
            }
            (true, _) => continue,
            (false, "DATA") => {
                in_message = true;
                b"354 send the message\r\n"
            }
            (false, "QUIT") => b"221 closing\r\n",
            (false, _) => b"250 parity.test\r\n",
        };
        if writer.write_all(reply).await.is_err() || line == "QUIT" {
            break;
        }
    }
}

pub(super) struct Delivered {
    pub(super) subject: String,
    pub(super) html_part: bool,
    pub(super) html: String,
}

// the DATA section with its dot-stuffing undone, read by mail-parser, which unfolds the headers and undoes the body's transfer encoding
pub(super) fn delivered(transcript: &[String]) -> Delivered {
    let data: Vec<&str> = transcript
        .iter()
        .skip_while(|line| line.as_str() != "DATA")
        .skip(1_usize)
        .take_while(|line| line.as_str() != ".")
        .map(|line| {
            line.strip_prefix('.')
                .filter(|rest| rest.starts_with('.'))
                .unwrap_or(line.as_str())
        })
        .collect();
    let raw = data.join("\r\n");
    let message = MessageParser::default().parse(&raw).unwrap();
    Delivered {
        subject: message.subject().unwrap().to_owned(),
        html_part: message.is_content_type("text", "html"),
        html: message.body_html(0_usize).unwrap().into_owned(),
    }
}
