use std::future::pending;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::StatusCode;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use chrono::Utc;
use rstest::rstest;
use tokio::sync::Notify;
use tokio::time::timeout;

use super::{
    FakeProcessor, FakeReply, WritingHooks, get, master_config, no_cache_store, refusal, rig_over,
    state_for,
};
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::responses_read_routes::processor::{
    ProviderOperation, ProviderOutcome, ResponsesProcessor,
};
use crate::app::inference::attempt_logging::AttemptLogging;
use crate::app::inference::attempt_logging::tests::recording;
use crate::proxy_logging::failure_ports::tests::record_failures;
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::routes::chat::call_hooks::tests::drain_tasks;

struct PendingAttempt {
    attempts: Arc<AttemptLogging>,
    queued: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl ResponsesProcessor for PendingAttempt {
    async fn invoke(
        &self,
        _operation: ProviderOperation,
        _data: JsonMap,
        _auth: &UserAPIKeyAuth,
        logging: &Arc<Mutex<LoggingState>>,
    ) -> Result<ProviderOutcome, LlmApiFailure> {
        let handle = LoggingHandle {
            state: Arc::clone(logging),
            correlation: Arc::default(),
            deferred: Arc::default(),
        };
        let started = Utc::now().fixed_offset();
        let attempts = Arc::clone(&self.attempts);
        let release = Arc::clone(&self.release);
        let tasks = &self.attempts.exit.runtime.executor.tasks;
        drop(tasks.spawn(async move {
            release.notified().await;
            attempts
                .failed(&handle, &plain_error("provider failed"), None, started)
                .await;
        }));
        self.queued.notify_one();
        pending().await
    }
}

#[rstest]
#[case::proxy_first(true)]
#[case::attempt_first(false)]
#[tokio::test]
async fn read_hooks_queued_failure(#[case] proxy_first: bool) {
    let server = state_for(&master_config());
    let seen = record_failures(&server);
    let release = Arc::new(Notify::new());
    let queued = Arc::new(Notify::new());
    let processor = PendingAttempt {
        attempts: recording(&server).0,
        queued: Arc::clone(&queued),
        release: Arc::clone(&release),
    };
    let fake = FakeProcessor::new(FakeReply::Get);
    let rig = rig_over(server, Arc::new(processor), fake, no_cache_store());
    rig.test.hooks.set_during(Err(refusal()));
    let hooks = WritingHooks {
        inner: Arc::clone(&rig.test.hooks),
        wait_for_log: Some(queued),
        metadata: JsonMap::new(),
    };
    install_hooks_service(&rig.test.logging, Arc::new(hooks));
    let answer = timeout(Duration::from_secs(10), get(&rig)).await.unwrap();
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    let handed = rig.test.hooks.failure_logging();
    assert_eq!(handed.len(), 1);
    assert!(seen.call_ids().is_empty());
    if !proxy_first {
        release.notify_one();
        drain_tasks(&rig.server).await;
        assert_eq!(seen.call_ids().len(), 1);
    }
    // The recording hook hands back the proxy-only handler so each dispatch can run first.
    handed[0].async_failure_handler(&refusal(), "").await;
    assert_eq!(seen.call_ids().len(), 1);
    if proxy_first {
        release.notify_one();
    }
    drain_tasks(&rig.server).await;
    assert_eq!(seen.call_ids(), [Some(String::from("read-call"))]);
}
