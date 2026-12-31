use super::{Enabled, MODEL, launch, lock, telemetry};
use opentelemetry::Context;
use opentelemetry_sdk::error::{OTelSdkError, OTelSdkResult};
use opentelemetry_sdk::trace::{SdkTracerProvider, Span as SdkSpan, SpanData, SpanProcessor};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;
use tokio::sync::Notify;

#[derive(Debug)]
struct SlowDrain {
    started: Arc<Notify>,
    release: Mutex<mpsc::Receiver<()>>,
}
impl SpanProcessor for SlowDrain {
    fn on_start(&self, _span: &mut SdkSpan, _context: &Context) {}
    fn on_end(&self, _span: SpanData) {}
    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }
    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        assert_eq!(timeout, Duration::from_secs(5));
        self.started.notify_one();
        lock(&self.release).recv_timeout(timeout).unwrap();
        Err(OTelSdkError::Timeout(timeout))
    }
}

#[tokio::test(start_paused = true)]
async fn join_slow_shutdown() {
    let boot = launch(MODEL, "127.0.0.1:1", "otel", "NO_CONTENT", Enabled).await;
    let runtime = boot.state.callback_loggers.runtime.as_ref().unwrap();
    let started = Arc::new(Notify::new());
    let (release, rx) = mpsc::sync_channel(1);
    let processor = SlowDrain {
        started: Arc::clone(&started),
        release: Mutex::new(rx),
    };
    *lock(&runtime.published) = Some(
        SdkTracerProvider::builder()
            .with_span_processor(processor)
            .build(),
    );
    let state = Arc::clone(&boot.state);
    let drain = boot
        .state
        .shared
        .http
        .tracker
        .spawn(async move { telemetry::published::stop(&state).await });
    started.notified().await;
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(6)).await;
    tokio::task::yield_now().await;
    assert!(!drain.is_finished());
    release.send(()).unwrap();
    drain.await.unwrap();
}
