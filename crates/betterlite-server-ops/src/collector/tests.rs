#![cfg(test)]

use std::fs::read;
use std::future::ready;
use std::io;
use std::os::unix::fs::FileTypeExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::collector::CollectorAddress;
use betterlite_test_ports::reserved_port::ReservedPort;
use rstest::rstest;
use tempfile::tempdir;
use tokio::fs::{create_dir, metadata, write};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, duplex};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::sync::{oneshot, watch};
use tokio::task::{JoinSet, yield_now};
use tokio::time::{Instant, sleep, timeout};
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::{MakeWriter, fmt};

use super::line::{CollectorFrame, MAX_EVENT_BYTES, decode_collector_line};
use super::server::{
    CollectorError, CollectorReport, ConsumerCore, Counters, SpendEventConsumer, SpendEventError,
    SpendEventHandler, serve_connection,
};
use crate::callback_replay::records::decode_callback_logs;

#[derive(Default)]
struct RecordingHandler {
    events: Mutex<Vec<Vec<u8>>>,
    failures: Mutex<Vec<Vec<u8>>>,
}

impl RecordingHandler {
    fn events(&self) -> Vec<Vec<u8>> {
        self.events.lock().unwrap().clone()
    }

    fn reject(&self, line: &[u8]) {
        self.failures.lock().unwrap().push(line.to_vec());
    }
}

#[async_trait]
impl SpendEventHandler for RecordingHandler {
    async fn handle(&self, line: Vec<u8>) -> Result<(), SpendEventError> {
        let rejected = self
            .failures
            .lock()
            .unwrap()
            .iter()
            .any(|failure| failure == &line);
        self.events.lock().unwrap().push(line);
        if rejected {
            return Err(SpendEventError::Failed {
                message: "rejected".to_owned(),
            });
        }
        Ok(())
    }
}

fn handler_for(handler: &Arc<RecordingHandler>) -> Arc<dyn SpendEventHandler> {
    Arc::<RecordingHandler>::clone(handler)
}

fn core(handler: &Arc<RecordingHandler>, limit: usize) -> (ConsumerCore, Arc<Counters>) {
    let counters = Arc::new(Counters::default());
    (
        ConsumerCore {
            handler: handler_for(handler),
            counters: Arc::clone(&counters),
            limit,
        },
        counters,
    )
}

fn counts(counters: &Counters) -> (usize, usize, usize) {
    (
        counters.received.load(Ordering::Relaxed),
        counters.handled.load(Ordering::Relaxed),
        counters.failed.load(Ordering::Relaxed),
    )
}

fn unix_address(path: &Path) -> CollectorAddress {
    CollectorAddress::Unix {
        path: path.to_str().unwrap().to_owned(),
    }
}

async fn wait_for_events(handler: &RecordingHandler, count: usize) {
    let deadline = Instant::now().checked_add(Duration::from_secs(5)).unwrap();
    while handler.events().len() < count {
        assert!(
            Instant::now() < deadline,
            "the handler never saw {count} events"
        );
        sleep(Duration::from_millis(2)).await;
    }
}

async fn connect_unix(path: &Path) -> UnixStream {
    let deadline = Instant::now().checked_add(Duration::from_secs(5)).unwrap();
    loop {
        match UnixStream::connect(path).await {
            Ok(stream) => return stream,
            Err(_) if Instant::now() < deadline => {
                sleep(Duration::from_millis(5)).await;
            }
            Err(error) => panic!("the collector socket never accepted: {error}"),
        }
    }
}

async fn connect_tcp(host: &str, port: u16) -> TcpStream {
    let deadline = Instant::now().checked_add(Duration::from_secs(5)).unwrap();
    loop {
        match TcpStream::connect((host, port)).await {
            Ok(stream) => return stream,
            Err(_) if Instant::now() < deadline => {
                sleep(Duration::from_millis(5)).await;
            }
            Err(error) => panic!("the collector port never accepted: {error}"),
        }
    }
}

async fn serve_duplex(
    input: &[u8],
    handler: &Arc<RecordingHandler>,
    limit: usize,
) -> ((usize, usize, usize), Vec<Vec<u8>>) {
    let (core, counters) = core(handler, limit);
    let (mut client, server) = duplex(1024);
    let (open, _open_receiver) = watch::channel(0_usize);
    let (_half_close, half_close_receiver) = watch::channel(false);
    let mut tasks = JoinSet::new();
    tasks.spawn(serve_connection(server, core, open, half_close_receiver));
    client.write_all(input).await.unwrap();
    client.shutdown().await.unwrap();
    while let Some(joined) = tasks.join_next().await {
        joined.unwrap();
    }
    (counts(&counters), handler.events())
}

async fn yield_to_the_reader() {
    for _ in 0..16_u8 {
        yield_now().await;
    }
}

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    fn text(&self) -> String {
        let bytes = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        String::from_utf8(bytes).expect("utf-8 log output")
    }
}

impl io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|_poisoned| io::Error::other("poisoned"))?
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for LogBuffer {
    type Writer = Self;

    fn make_writer(&self) -> Self::Writer {
        self.clone()
    }
}

fn capture_logs() -> (LogBuffer, DefaultGuard) {
    let buffer = LogBuffer::default();
    let subscriber = fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}

#[test]
fn decodes_a_newline_at_the_exact_limit() {
    let line = b"abcd\n";
    assert_eq!(
        decode_collector_line(line, 4),
        CollectorFrame::Complete(b"abcd")
    );
}

#[test]
fn rejects_a_newline_one_byte_past_the_limit() {
    let line = b"abcde\n";
    assert_eq!(decode_collector_line(line, 4), CollectorFrame::OverLimit);
}

#[test]
fn keeps_an_unterminated_line_within_the_limit() {
    assert_eq!(decode_collector_line(b"abcd", 4), CollectorFrame::Split);
    assert_eq!(
        decode_collector_line(b"abcde", 4),
        CollectorFrame::OverLimit
    );
}

#[test]
fn decodes_an_empty_complete_line() {
    assert_eq!(
        decode_collector_line(b"\n", 0),
        CollectorFrame::Complete(b"")
    );
    assert_eq!(decode_collector_line(b"", 0), CollectorFrame::Split);
}

#[test]
fn the_event_limit_is_sixty_four_mebibytes() {
    assert_eq!(MAX_EVENT_BYTES, 64 * 1024 * 1024);
}

#[tokio::test]
async fn serves_complete_lines_in_order() {
    let handler = Arc::new(RecordingHandler::default());
    let (counts, events) = serve_duplex(b"one\ntwo\nthree\n", &handler, 64).await;
    assert_eq!(counts, (3, 3, 0));
    assert_eq!(
        events,
        vec![b"one".to_vec(), b"two".to_vec(), b"three".to_vec()]
    );
}

#[tokio::test]
async fn joins_a_line_split_across_reads() {
    let handler = Arc::new(RecordingHandler::default());
    let (core, counters) = core(&handler, 64);
    let (mut client, server) = duplex(64);
    let (open, _open_receiver) = watch::channel(0_usize);
    let (_half_close, half_close_receiver) = watch::channel(false);
    let mut tasks = JoinSet::new();
    tasks.spawn(serve_connection(server, core, open, half_close_receiver));
    client.write_all(b"par").await.unwrap();
    yield_to_the_reader().await;
    assert_eq!(handler.events(), Vec::<Vec<u8>>::new());
    client.write_all(b"t\n").await.unwrap();
    client.shutdown().await.unwrap();
    while let Some(joined) = tasks.join_next().await {
        joined.unwrap();
    }
    assert_eq!(handler.events(), vec![b"part".to_vec()]);
    assert_eq!(counts(&counters), (1, 1, 0));
}

#[tokio::test]
async fn discards_a_truncated_final_line() {
    let (logs, _guard) = capture_logs();
    let handler = Arc::new(RecordingHandler::default());
    let (counts, events) = serve_duplex(b"one\npartial", &handler, 64).await;
    assert_eq!(counts, (1, 1, 0));
    assert_eq!(events, vec![b"one".to_vec()]);
    assert!(
        logs.text()
            .contains("collector: discarding truncated event")
    );
}

#[tokio::test]
async fn closes_the_connection_after_a_line_over_the_limit() {
    let handler = Arc::new(RecordingHandler::default());
    let (core, counters) = core(&handler, 8);
    let (mut client, server) = duplex(1024);
    let (open, _open_receiver) = watch::channel(0_usize);
    let (_half_close, half_close_receiver) = watch::channel(false);
    let mut tasks = JoinSet::new();
    tasks.spawn(serve_connection(server, core, open, half_close_receiver));
    client.write_all(b"ok\n123456789\n").await.unwrap();
    let mut byte = [0_u8; 1];
    let read = timeout(Duration::from_secs(1), client.read(&mut byte))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read, 0);
    while let Some(joined) = tasks.join_next().await {
        joined.unwrap();
    }
    assert_eq!(handler.events(), vec![b"ok".to_vec()]);
    assert_eq!(counts(&counters), (1, 1, 0));
}

#[tokio::test]
async fn keeps_reading_after_a_failed_event() {
    let handler = Arc::new(RecordingHandler::default());
    handler.reject(b"bad");
    let (counts, events) = serve_duplex(b"bad\ngood\n", &handler, 64).await;
    assert_eq!(counts, (2, 1, 1));
    assert_eq!(events, vec![b"bad".to_vec(), b"good".to_vec()]);
}

#[tokio::test]
async fn half_close_ends_the_producer_side() {
    let handler = Arc::new(RecordingHandler::default());
    let (core, counters) = core(&handler, 64);
    let (mut client, server) = duplex(1024);
    let (open, _open_receiver) = watch::channel(0_usize);
    let (half_close, half_close_receiver) = watch::channel(false);
    let mut tasks = JoinSet::new();
    tasks.spawn(serve_connection(server, core, open, half_close_receiver));
    client.write_all(b"one\n").await.unwrap();
    let mut byte = [0_u8; 1];
    timeout(Duration::from_millis(100), client.read(&mut byte))
        .await
        .unwrap_err();
    half_close.send(true).unwrap();
    let read = timeout(Duration::from_secs(1), client.read(&mut byte))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read, 0);
    client.shutdown().await.unwrap();
    while let Some(joined) = tasks.join_next().await {
        joined.unwrap();
    }
    assert_eq!(handler.events(), vec![b"one".to_vec()]);
    assert_eq!(counts(&counters), (1, 1, 0));
}

#[tokio::test]
async fn drains_a_complete_line_before_stopping() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("collector.sock");
    let address = unix_address(&path);
    let handler = Arc::new(RecordingHandler::default());
    let consumer = Arc::new(SpendEventConsumer::new(handler_for(&handler)));
    let (stop, stop_receiver) = oneshot::channel();
    let runner = Arc::clone(&consumer);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        runner
            .run(&address, Duration::from_secs(1), async {
                stop_receiver.await.unwrap_or(());
            })
            .await
    });
    let mut client = connect_unix(&path).await;
    client.write_all(b"one\n").await.unwrap();
    wait_for_events(&handler, 1).await;
    stop.send(()).unwrap();
    let mut byte = [0_u8; 1];
    let read = timeout(Duration::from_secs(2), client.read(&mut byte))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read, 0);
    drop(client);
    let report = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert_eq!(
        report,
        CollectorReport {
            received: 1,
            handled: 1,
            failed: 0,
            cut: 0,
        }
    );
}

#[tokio::test]
async fn cuts_a_producer_that_stays_open_past_the_drain_timeout() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("collector.sock");
    let address = unix_address(&path);
    let handler = Arc::new(RecordingHandler::default());
    let consumer = Arc::new(SpendEventConsumer::new(handler_for(&handler)));
    let (stop, stop_receiver) = oneshot::channel();
    let runner = Arc::clone(&consumer);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        runner
            .run(&address, Duration::from_millis(50), async {
                stop_receiver.await.unwrap_or(());
            })
            .await
    });
    let mut client = connect_unix(&path).await;
    client.write_all(b"one\n").await.unwrap();
    wait_for_events(&handler, 1).await;
    stop.send(()).unwrap();
    let report = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert_eq!(
        report,
        CollectorReport {
            received: 1,
            handled: 1,
            failed: 0,
            cut: 1,
        }
    );
    drop(client);
}

#[tokio::test]
async fn creates_missing_parent_directories() {
    let directory = tempdir().unwrap();
    // the gate's mutants TMPDIR is near SUN_LEN, so the missing parents stay one character each
    let path = directory.path().join("n").join("d").join("sock");
    let consumer = SpendEventConsumer::new(handler_for(&Arc::new(RecordingHandler::default())));
    let report = consumer
        .run(&unix_address(&path), Duration::from_millis(10), ready(()))
        .await
        .unwrap();
    assert_eq!(report.received, 0);
    let metadata = metadata(&path).await.unwrap();
    assert!(metadata.file_type().is_socket());
}

#[tokio::test]
async fn replaces_a_stale_socket_file() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("collector.sock");
    write(&path, b"stale").await.unwrap();
    let consumer = SpendEventConsumer::new(handler_for(&Arc::new(RecordingHandler::default())));
    consumer
        .run(&unix_address(&path), Duration::from_millis(10), ready(()))
        .await
        .unwrap();
    let metadata = metadata(&path).await.unwrap();
    assert!(metadata.file_type().is_socket());
}

#[tokio::test]
async fn refuses_a_socket_path_whose_parent_is_a_file() {
    let directory = tempdir().unwrap();
    let blocker = directory.path().join("blocker");
    write(&blocker, b"not a folder").await.unwrap();
    let path = blocker.join("collector.sock");
    let consumer = SpendEventConsumer::new(handler_for(&Arc::new(RecordingHandler::default())));
    let error = consumer
        .run(&unix_address(&path), Duration::from_millis(10), ready(()))
        .await
        .unwrap_err();
    assert!(matches!(error, CollectorError::Directory { .. }));
}

#[tokio::test]
async fn refuses_to_unlink_a_socket_path_that_is_a_directory() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("collector.sock");
    create_dir(&path).await.unwrap();
    let consumer = SpendEventConsumer::new(handler_for(&Arc::new(RecordingHandler::default())));
    let error = consumer
        .run(&unix_address(&path), Duration::from_millis(10), ready(()))
        .await
        .unwrap_err();
    assert!(matches!(error, CollectorError::StaleSocket { .. }));
}

#[tokio::test]
async fn refuses_a_tcp_port_that_is_already_taken() {
    let taken = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = taken.local_addr().unwrap().port();
    let address = CollectorAddress::Tcp {
        host: "127.0.0.1".to_owned(),
        port,
    };
    let consumer = SpendEventConsumer::new(handler_for(&Arc::new(RecordingHandler::default())));
    let error = consumer
        .run(&address, Duration::from_millis(10), ready(()))
        .await
        .unwrap_err();
    assert!(matches!(error, CollectorError::Bind { .. }));
}

#[tokio::test]
async fn serves_a_tcp_producer() {
    let reserved = ReservedPort::bind().unwrap();
    let host = "127.0.0.1";
    let port = reserved.address.port();
    let address = CollectorAddress::Tcp {
        host: host.to_owned(),
        port,
    };
    let handler = Arc::new(RecordingHandler::default());
    let consumer = Arc::new(SpendEventConsumer::new(handler_for(&handler)));
    let (stop, stop_receiver) = oneshot::channel();
    let runner = Arc::clone(&consumer);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        runner
            .run(&address, Duration::from_secs(1), async {
                stop_receiver.await.unwrap_or(());
            })
            .await
    });
    let mut client = connect_tcp(host, port).await;
    client.write_all(b"one\ntwo\n").await.unwrap();
    wait_for_events(&handler, 2).await;
    stop.send(()).unwrap();
    let mut byte = [0_u8; 1];
    let read = timeout(Duration::from_secs(2), client.read(&mut byte))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read, 0);
    drop(client);
    let report = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert_eq!((report.received, report.handled, report.cut), (2, 2, 0));
}

#[test]
fn corpus_seeds_frame_at_short_limits() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/spend_ingress");
    let exact = read(root.join("exact_limit.bin")).unwrap();
    assert!(matches!(
        decode_collector_line(&exact, 64),
        CollectorFrame::Complete(_)
    ));
    assert_eq!(decode_collector_line(&exact, 63), CollectorFrame::OverLimit);
    let split = read(root.join("split_newline.bin")).unwrap();
    assert_eq!(decode_collector_line(&split, 64), CollectorFrame::Split);
    let long = read(root.join("over_limit.bin")).unwrap();
    assert_eq!(decode_collector_line(&long, 8), CollectorFrame::OverLimit);
}

#[rstest]
fn replays_the_spend_ingress_corpus(#[files("fuzz/corpus/spend_ingress/*")] path: PathBuf) {
    let bytes = read(&path).unwrap();
    let name = path.file_name().unwrap().to_str().unwrap().to_owned();
    let line = match decode_collector_line(&bytes, MAX_EVENT_BYTES) {
        CollectorFrame::Complete(line) => line,
        CollectorFrame::Split => bytes.as_slice(),
        CollectorFrame::OverLimit => return,
    };
    let decoded = decode_callback_logs(line);
    if name.starts_with("valid_") || name.starts_with("invalid_") {
        assert_eq!(decoded.is_ok(), name.starts_with("valid_"), "{name}");
    }
}
