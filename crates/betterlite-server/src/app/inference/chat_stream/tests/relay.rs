use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use betterlite_openai::chat::ChatRequest;
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use futures_util::{FutureExt as _, TryStreamExt as _};
use rust_decimal::Decimal;
use serde::Deserialize;
use tokio::sync::oneshot;
use tokio_util::task::TaskTracker;

use super::{
    ChunkLog, DONE, FIRST, LAST, WITH_USAGE, booted, config, item_source, priced_items, sse,
};
use crate::stream_chunks::StreamItem;

type Pause = (oneshot::Sender<()>, oneshot::Receiver<()>);
static ASSEMBLY_PAUSE: Mutex<Option<Pause>> = Mutex::new(None);

fn paused_clock() -> SystemTime {
    let pause = ASSEMBLY_PAUSE.lock().unwrap().take();
    if let Some((started, release)) = pause {
        started.send(()).unwrap();
        release.blocking_recv().unwrap();
    }
    SystemTime::now()
}

#[tokio::test]
async fn deployment_assembly_runs_on_the_tracker() {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let tracker = TaskTracker::new();
    let mut source = item_source(&server, sse(&[FIRST, DONE]), &ChunkLog::default(), &tracker);
    Arc::get_mut(&mut source.end.logging).unwrap().now = paused_clock;
    source.include_usage = true;
    let request = ChatRequest::parse(WITH_USAGE.as_bytes()).unwrap();
    let selection = Some((0, Arc::clone(&source.counter), SystemTime::now()));
    let deployment = server.executor.deployments.first().unwrap();
    let (items, _billing) =
        priced_items(source, deployment, Arc::clone(&server), &request, selection);
    let (started, running) = oneshot::channel();
    let (release, proceed) = oneshot::channel();
    *ASSEMBLY_PAUSE.lock().unwrap() = Some((started, proceed));
    let collecting = tokio::spawn(items.try_collect::<Vec<_>>());

    tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .unwrap()
        .unwrap();
    tracker.close();
    let active = !tracker.is_empty();
    let waiting = tracker.wait().now_or_never().is_none();
    release.send(()).unwrap();

    assert!(active);
    assert!(waiting);
    assert_eq!(collecting.await.unwrap().unwrap().len(), 3);
    tracker.wait().await;
}

#[derive(Deserialize)]
struct Closing {
    usage: Usage,
    system_fingerprint: Option<String>,
    service_tier: Option<String>,
}

async fn billed_usage(frames: &[&str]) -> Closing {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let log = ChunkLog::default();
    let mut source = item_source(&server, sse(frames), &log, &TaskTracker::new());
    source.include_usage = true;
    let request = ChatRequest::parse(WITH_USAGE.as_bytes()).unwrap();
    let selection = Some((0, Arc::clone(&source.counter), SystemTime::now()));
    let deployment = server.executor.deployments.first().unwrap();
    let (items, _billing) =
        priced_items(source, deployment, Arc::clone(&server), &request, selection);
    let collected: Vec<_> = items.try_collect().await.unwrap();
    let StreamItem::Chunk(closing) = collected.last().unwrap() else {
        panic!("missing closing usage")
    };
    serde_json::from_slice(&serde_json::to_vec(&closing.body).unwrap()).unwrap()
}

const BILLING_AUDIO: &str = concat!(
    r#"data: {"id":"c","object":"chat.completion.chunk","created":7,"model":"gpt-4o-mini","#,
    r#""choices":[{"index":0,"delta":{"audio":{"data":"A","transcript":"paid"}}}],"usage":{"prompt_tokens":4,"completion_tokens":2,"total_tokens":6,"cost":0.0125}}"#,
    "\n\n"
);
const BILLING_UPDATE: &str = concat!(
    r#"data: {"id":"c","object":"chat.completion.chunk","created":7,"model":"gpt-4o-mini","#,
    r#""choices":[],"service_tier":"flex","usage":{"prompt_tokens":4,"completion_tokens":3,"total_tokens":7,"cost":null}}"#,
    "\n\n"
);

#[tokio::test]
async fn billed_audio_failure_uses_reported_totals() {
    let closing = billed_usage(&[BILLING_AUDIO, LAST, BILLING_UPDATE, DONE]).await;
    assert_eq!(closing.usage.total_tokens, 7);
    assert_eq!(closing.usage.cost, Some(Decimal::new(125, 4)));
    assert!(closing.usage.completion_tokens_details.is_none());
}

#[tokio::test]
async fn billed_closing_usage_takes_metadata_from_content_and_stop() {
    let content = FIRST.replace(
        r#""created":7"#,
        r#""created":7,"system_fingerprint":"fp1","usage":{"cost":0.0125}"#,
    );
    let stop = LAST
        .replace(
            r#""created":7"#,
            r#""created":7,"system_fingerprint":null,"service_tier":"priority""#,
        )
        .replace(r#""content":"bye""#, "");
    let update = BILLING_UPDATE.replace(r#""cost":null"#, r#""cost":0.025"#);
    let closing = billed_usage(&[&content, &stop, &update, DONE]).await;
    assert_eq!(closing.system_fingerprint, None);
    assert_eq!(closing.service_tier.as_deref(), Some("priority"));
    assert_eq!(closing.usage.cost, Some(Decimal::new(25, 3)));
}
