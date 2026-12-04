#![cfg(test)]

use std::sync::{Arc, Mutex};

use futures_util::StreamExt as _;
use rstest::rstest;
use serde::Deserialize;
use tokio::runtime::Builder;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::fmt::writer::MutexGuardWriter;

use super::super::error::ChatMcpError;
use super::super::records::ChatMcpLoopResult;
use super::support::{Fixture, ReplyMode, chunk};
use betterlite_openai::chat::execution::ChatError;
use futures_util::stream;

struct Captured(Arc<Mutex<Vec<u8>>>);

impl<'writer> MakeWriter<'writer> for Captured {
    type Writer = MutexGuardWriter<'writer, Vec<u8>>;

    fn make_writer(&'writer self) -> Self::Writer {
        self.0.make_writer()
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct Record {
    level: String,
    fields: Fields,
}
#[derive(Debug, Deserialize, PartialEq, Eq)]
struct Fields {
    message: String,
}

#[rstest]
#[case::created(
    ReplyMode::Normal,
    "DEBUG:Follow-up stream created successfully|DEBUG:Follow-up stream iterator created|DEBUG:Follow-up chunk yielded|DEBUG:Follow-up stream exhausted"
)]
#[case::missing(
    ReplyMode::Completion,
    "WARN:Follow-up response is not a CustomStreamWrapper|WARN:Follow-up stream was not created despite having tool results"
)]
fn lifecycle_diagnostics(#[case] mode: ReplyMode, #[case] expected: &str) {
    let output = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::fmt()
        .json()
        .without_time()
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(Captured(Arc::clone(&output)))
        .finish();
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    tracing::subscriber::with_default(subscriber, || {
        runtime.block_on(async {
            let mut fixture = Fixture::new(true);
            fixture.reply = mode;
            let ChatMcpLoopResult::Stream(mut response) =
                fixture.run(fixture.initial_stream()).await.unwrap()
            else {
                panic!("stream")
            };
            while let Some(item) = response.next().await {
                item.unwrap();
            }
        })
    });
    let bytes = output.lock().unwrap();
    let records = bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice::<Record>(line).unwrap())
        .filter(|record| record.fields.message.starts_with("Follow-up"))
        .map(|record| format!("{}:{}", record.level, record.fields.message))
        .collect::<Vec<_>>();
    assert_eq!(records.join("|"), expected);
}

#[test]
fn drain_failure_logs_error() {
    let output = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::fmt()
        .json()
        .without_time()
        .with_writer(Captured(Arc::clone(&output)))
        .finish();
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    tracing::subscriber::with_default(subscriber, || runtime.block_on(drain_failure()));
    let bytes = output.lock().unwrap();
    let records = bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice::<Record>(line).unwrap())
        .collect::<Vec<_>>();
    assert!(records.iter().any(|record| record.level == "ERROR" && record.fields.message == "Error draining inner MCP stream after final chunk; spend logging may be incomplete"));
}

async fn drain_failure() {
    let fixture = Fixture::new(true);
    let initial = ChatMcpLoopResult::Stream(
        stream::iter([
            Ok(chunk(r#"{"content":"finished"}"#, Some("stop"))),
            Err(ChatMcpError::Completion(ChatError::Timeout)),
        ])
        .boxed(),
    );
    let ChatMcpLoopResult::Stream(mut response) = fixture.run(initial).await.unwrap() else {
        panic!("stream")
    };
    response.next().await.unwrap().unwrap();
    assert!(response.next().await.is_none());
}
