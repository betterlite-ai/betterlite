use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::registry::Registration;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::future::{Either, select};
use indexmap::IndexMap;
use scopeguard::guard;
use tokio::sync::Notify;
use tokio::task::yield_now;
use tokio::time::timeout;
use tower::ServiceExt as _;

use super::{ANSWER, edit_posted, gateway, refusal};
use crate::app::inference::handler_hooks::tests::{SlowLogger, WritingHooks};
use crate::app::inference::success_logging::tests::recording::record_successes;
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::state::logging_wiring::Slot;

const FAILED: &str = r#"{"error":{"message":"provider failed","type":"server_error"}}"#;

#[derive(Default)]
struct PausedFailure {
    entered: Arc<Notify>,
    release: Notify,
}

#[async_trait]
impl CallbackLogger for PausedFailure {
    fn callback_name(&self) -> &'static str {
        "paused_failure"
    }

    async fn async_log_failure_event(&self, _event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok(())
    }
}

// the attempt's failure logger holds the state, so the refused edit waits in its cancellation snapshot when the client leaves
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_hooks_drop_while_the_cancelled_edit_snapshots() {
    let (app, server, test, _upstream) = gateway("500 Failed", FAILED).await;
    let logger = Arc::new(PausedFailure::default());
    let identity = CallbackIdentity {
        class_name: logger.callback_name().to_owned(),
        attributes: IndexMap::new(),
    };
    let sink: Arc<dyn CallbackLogger> = Arc::<PausedFailure>::clone(&logger);
    let mut registry = server.shared.callbacks.write().unwrap();
    let registered = registry.register(
        identity,
        CallbackSink::Logger(sink),
        CallbackList::Callbacks,
    );
    drop(registry);
    assert_eq!(registered, Registration::Registered);
    let limiter = test.logging.limiter.get().unwrap();
    let _claimed = limiter.stashes.claim(Some("client-call"));
    let _dynamic = test.logging.dynamic_stashes.claim(Some("client-call"));
    test.hooks.set_during(Err(refusal()));
    let writing = WritingHooks {
        inner: Arc::clone(&test.hooks),
        wait_for_log: Some(Arc::clone(&logger.entered)),
        metadata: JsonMap::new(),
    };
    install_hooks_service(&test.logging, Arc::new(writing));
    let release = guard(&logger.release, Notify::notify_one);
    let request = server.shared.http.tracker.spawn(app.oneshot(edit_posted()));
    timeout(Duration::from_secs(10), async {
        while test.hooks.calls().during.is_empty() {
            yield_now().await;
        }
        assert!(!test.logging.dynamic_stashes.is_empty());
        request.abort();
        assert!(matches!(request.await, Err(error) if error.is_cancelled()));
        while !limiter.stashes.is_empty() || !test.logging.dynamic_stashes.is_empty() {
            yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(release);
    drain_tasks(&server).await;
}

#[tokio::test]
async fn proxy_hooks_drop_during_edit() {
    let (app, server, test, upstream) = gateway("200 OK", ANSWER).await;
    let limiter = test.logging.limiter.get().unwrap();
    let _claimed = limiter.stashes.claim(Some("client-call"));
    let _dynamic = test.logging.dynamic_stashes.claim(Some("client-call"));
    let writing = WritingHooks {
        inner: Arc::clone(&test.hooks),
        wait_for_log: Some(Arc::new(Notify::new())),
        metadata: JsonMap::new(),
    };
    install_hooks_service(&test.logging, Arc::new(writing));
    let logger = Arc::new(SlowLogger::default());
    record_successes(&server, &logger);
    let wiring = Slot::wiring(&server).unwrap();
    test.logging
        .register_limiter_loggers(&mut wiring.success.registry.write().unwrap());
    logger.release.notify_one();
    let request = Box::pin(app.oneshot(edit_posted()));
    let logged = Box::pin(logger.entered.notified());
    let result = timeout(Duration::from_secs(10), select(request, logged))
        .await
        .unwrap();
    let Either::Right(((), stalled)) = result else {
        panic!("the edit answered while its during-call hook was pending");
    };
    drain_tasks(&server).await;
    assert_eq!(logger.seen.logged().len(), 1);
    assert!(!limiter.stashes.is_empty());
    assert!(!test.logging.dynamic_stashes.is_empty());
    drop(stalled);
    drain_tasks(&server).await;
    assert!(limiter.stashes.is_empty());
    assert!(test.logging.dynamic_stashes.is_empty());
    assert!(upstream.finish().is_ok());
}
