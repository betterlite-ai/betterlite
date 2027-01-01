use std::sync::Arc;
use std::time::Duration;

use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::future::{Either, select};
use tokio::sync::Notify;
use tokio::time::timeout;
use tower::ServiceExt as _;

use super::{ANSWER, edit_posted, gateway};
use crate::app::inference::handler_hooks::tests::{SlowLogger, WritingHooks};
use crate::app::inference::success_logging::tests::recording::record_successes;
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::state::logging_wiring::Slot;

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
