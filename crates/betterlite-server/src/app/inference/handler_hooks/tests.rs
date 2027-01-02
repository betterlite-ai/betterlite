#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::HeaderMap;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::operation::moderation::ModerationFailure;
use betterlite_core::routes::CallType;
use betterlite_error::rate_limit::{ProxyRateLimitError, ProxyRateLimitErrorInit};
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::future::BoxFuture;
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;

use super::HandlerHooks;
use super::moderation::ModerationHooks;
use crate::api::image_routes::hooks::ImageHooks;
use crate::api::rerank_routes::{RerankHooks as _, failure::RerankFailure, success::object_of};
use crate::app::inference::success_logging::tests::recording::SeenSuccesses;
use crate::failure_hook::hook::FailureHookInput;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::management_effects::wrapper::default_management_auth;
use crate::proxy_logging::adapters::limiter::error::rate_limited_error;
use crate::proxy_logging::ports::{DuringCall, HeadersCall, PreCall, ProxyHooks, SuccessCall};
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::{RecordingProxyHooks, TestProxyLogging, proxy_logging};
use crate::routes::chat::call_hooks::CallFailure;

pub(crate) fn limiter_refusal(headers: &str) -> ProxyHookError {
    let limited = ProxyRateLimitError::new(ProxyRateLimitErrorInit {
        detail: JsonValue::String(String::from("limited")),
        headers: serde_json::from_str(headers).unwrap(),
        category: None,
        rate_limit_type: None,
        model: None,
        llm_provider: None,
    })
    .unwrap();
    rate_limited_error(&limited)
}

// JSON for the tests through serde_json's parser, so no banned object path reaches the lint table
fn object(text: &str) -> JsonMap {
    serde_json::from_str(text).unwrap()
}

fn hooks(test: &TestProxyLogging, tasks: &TaskTracker) -> HandlerHooks {
    HandlerHooks {
        logging: Arc::clone(&test.logging),
        tasks: tasks.clone(),
    }
}

#[tokio::test]
async fn pre_call_answers_what_the_hooks_set() {
    let test = proxy_logging().unwrap();
    test.hooks
        .set_pre_call(Ok(Some(object(r#"{"model": "hooked"}"#))));
    let key = default_management_auth(None).unwrap();
    let mut data = object(r#"{"model": "tts", "input": "hello"}"#);
    let answer = hooks(&test, &TaskTracker::new())
        .pre_call(&key, &mut data, CallType::Aspeech)
        .await;
    assert_eq!(answer, Ok(()));
    assert_eq!(data, object(r#"{"model": "hooked"}"#));
    assert_eq!(test.hooks.calls().pre_calls, 1);
}

#[tokio::test]
async fn pre_call_refusal_keeps_the_data_it_was_handed() {
    let test = proxy_logging().unwrap();
    let refusal = ProxyHookError::Other(String::from("blocked"));
    test.hooks.set_pre_call(Err(refusal.clone()));
    let key = default_management_auth(None).unwrap();
    let mut data = object(r#"{"model": "tts"}"#);
    let answer = hooks(&test, &TaskTracker::new())
        .pre_call(&key, &mut data, CallType::Transcription)
        .await;
    assert_eq!(answer, Err(refusal));
    assert_eq!(data, object(r#"{"model": "tts"}"#));
}

#[tokio::test]
async fn succeeded_writes_success_on_the_tracker() {
    let test = proxy_logging().unwrap();
    let tasks = TaskTracker::new();
    hooks(&test, &tasks).succeeded("call-speech");
    tasks.close();
    tasks.wait().await;
    let expected = vec![(String::from("call-speech"), RequestStatus::Success)];
    assert_eq!(test.statuses.statuses(), expected);
}

#[tokio::test]
async fn response_headers_answers_the_hooks_headers() {
    let test = proxy_logging().unwrap();
    test.hooks.set_headers(BTreeMap::from([(
        String::from("x-hooked"),
        String::from("1"),
    )]));
    let key = default_management_auth(None).unwrap();
    let headers = hooks(&test, &TaskTracker::new())
        .response_headers(&JsonMap::new(), &key, &JsonValue::Null, &HeaderMap::new())
        .await;
    assert_eq!(headers["x-hooked"].to_str().unwrap(), "1");
    assert_eq!(test.hooks.calls().headers, 1);
}

#[tokio::test]
async fn failed_runs_the_failure_hook_once_with_no_logging_object() {
    let test = proxy_logging().unwrap();
    test.hooks.set_failure(Some(HttpException {
        status: 418,
        detail: String::from("a callback replaced the error"),
    }));
    let key = default_management_auth(None).unwrap();
    let error = ProxyHookError::Other(String::from("boom"));
    hooks(&test, &TaskTracker::new())
        .failed(&key, &object(r#"{"litellm_call_id": "call-1"}"#), &error)
        .await;
    assert_eq!(test.hooks.calls().failures, 1);
    assert!(test.hooks.failure_logging().is_empty());
}

#[tokio::test]
async fn moderation_forwards_edits_status_and_the_original_failure_once() {
    let test = proxy_logging().unwrap();
    let tasks = TaskTracker::new();
    let adapter = hooks(&test, &tasks);
    let port: &dyn ModerationHooks = &adapter;
    let key = default_management_auth(None).unwrap();
    let mut data = object(r#"{"input":"original"}"#);
    let edited = object(r#"{"input":"masked"}"#);
    test.hooks.set_pre_call(Ok(Some(edited.clone())));
    port.before_dispatch(&key, &mut data).await.unwrap();
    assert_eq!(data, edited);
    assert_eq!(test.hooks.calls().pre_calls, 1);
    port.record_success("moderation");
    tasks.close();
    tasks.wait().await;
    assert_eq!(
        test.statuses.statuses(),
        [(String::from("moderation"), RequestStatus::Success)]
    );

    test.hooks.set_failure(Some(HttpException {
        status: 418,
        detail: String::from("replacement"),
    }));
    let failure = ModerationFailure::plain(503, None, "unavailable");
    port.report_failure(&key, &data, &CallFailure::Call(failure))
        .await;
    assert_eq!(test.hooks.calls().failures, 1);
    assert_eq!(
        test.hooks.handed_failures()[0].error,
        ProxyHookError::Provider {
            status: 503,
            message: String::from("unavailable")
        }
    );
}

#[tokio::test]
async fn rerank_forwards_each_hook_once_and_drops_the_replacement() {
    let test = proxy_logging().unwrap();
    let tasks = TaskTracker::new();
    let adapter = hooks(&test, &tasks);
    let key = default_management_auth(None).unwrap();
    let data: RequestData = serde_json::from_str(r#"{"query":"original"}"#).unwrap();
    let edited = object(r#"{"query":"masked"}"#);
    test.hooks.set_pre_call(Ok(Some(edited.clone())));
    let hooked = adapter
        .pre_call_hook(&key, data, CallType::Rerank)
        .await
        .unwrap();
    assert_eq!(object_of(&hooked), edited);
    assert_eq!(test.hooks.calls().pre_calls, 1);
    adapter
        .update_request_status("rerank", RequestStatus::Success)
        .await;
    tasks.close();
    tasks.wait().await;
    assert_eq!(
        test.statuses.statuses(),
        [(String::from("rerank"), RequestStatus::Success)]
    );

    test.hooks.set_failure(Some(HttpException {
        status: 418,
        detail: String::from("replacement"),
    }));
    let failure = RerankFailure::http_exception(403, "blocked");
    let replacement = adapter
        .post_call_failure_hook(&key, &hooked, &failure)
        .await;
    assert_eq!(replacement, None);
    assert_eq!(test.hooks.calls().failures, 1);
    assert_eq!(
        test.hooks.handed_failures()[0].error,
        ProxyHookError::Http {
            status: 403,
            detail: String::from("blocked")
        }
    );
}

#[tokio::test]
async fn rerank_forwards_provider_status_and_message() {
    let test = proxy_logging().unwrap();
    let adapter = hooks(&test, &TaskTracker::new());
    let key = default_management_auth(None).unwrap();
    let failure = RerankFailure {
        status_code: Some(502),
        code: None,
        error_type: None,
        param: None,
        message: String::from("provider failed"),
        is_http_exception: false,
    };
    let answer = adapter
        .post_call_failure_hook(&key, &RequestData::new(), &failure)
        .await;
    assert_eq!(answer, None);
    assert_eq!(
        test.hooks.handed_failures()[0].error,
        ProxyHookError::Provider {
            status: 502,
            message: String::from("provider failed"),
        }
    );
}

#[tokio::test]
async fn rerank_forwards_a_proxy_failure_with_the_trusted_call_id() {
    let test = proxy_logging().unwrap();
    let adapter = hooks(&test, &TaskTracker::new());
    let key = default_management_auth(None).unwrap();
    let failure = RerankFailure {
        status_code: None,
        code: Some(String::from("409")),
        error_type: Some(String::from("conflict")),
        param: Some(String::from("query")),
        message: String::from("duplicate"),
        is_http_exception: false,
    };
    let data = serde_json::from_str(r#"{"litellm_call_id":"rank-409"}"#).unwrap();
    let answer = adapter.post_call_failure_hook(&key, &data, &failure).await;
    assert_eq!(answer, None);
    assert_eq!(
        test.hooks.handed_failures()[0].error,
        ProxyHookError::from(failure.to_proxy_exception("rank-409"))
    );
}

fn image_json(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

// a success logger that holds the dispatch, and so the logging state, longer than the test waits for the answer
#[derive(Default)]
pub(crate) struct SlowLogger {
    pub(crate) entered: Arc<Notify>,
    pub(crate) seen: SeenSuccesses,
    pub(crate) release: Notify,
}

#[async_trait]
impl CallbackLogger for SlowLogger {
    fn callback_name(&self) -> &'static str {
        "slow_logger"
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.entered.notify_one();
        timeout(Duration::from_secs(10), self.release.notified())
            .await
            .unwrap();
        self.seen.async_log_success_event(event).await
    }
}

// a failure logger that holds the failure dispatch, and so the logging state, until the test releases it
#[derive(Default)]
pub(crate) struct PausedFailure {
    pub(crate) entered: Arc<Notify>,
    pub(crate) release: Notify,
    pub(crate) success: Notify,
    pub(crate) failures: AtomicUsize,
}

#[async_trait]
impl CallbackLogger for PausedFailure {
    fn callback_name(&self) -> &'static str {
        "paused_failure"
    }

    async fn async_log_failure_event(&self, _event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.failures.fetch_add(1, Ordering::AcqRel);
        self.entered.notify_one();
        self.release.notified().await;
        Ok(())
    }

    async fn async_log_success_event(&self, _event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.success.notify_one();
        Ok(())
    }
}

// the recording hooks, with a post-call hook that writes into the request's metadata bucket and, from the deployment id it was handed, a hidden response header
pub(crate) struct WritingHooks {
    pub(crate) inner: Arc<RecordingProxyHooks>,
    pub(crate) metadata: JsonMap,
    pub(crate) wait_for_log: Option<Arc<Notify>>,
}

impl ProxyHooks for WritingHooks {
    fn pre_call_hook<'call>(
        &'call self,
        call: PreCall<'call>,
    ) -> BoxFuture<'call, Result<Option<JsonMap>, ProxyHookError>> {
        self.inner.pre_call_hook(call)
    }

    fn during_call_hook<'call>(
        &'call self,
        call: DuringCall<'call>,
    ) -> BoxFuture<'call, Result<(), ProxyHookError>> {
        Box::pin(async move {
            if let Some(entered) = &self.wait_for_log {
                entered.notified().await;
            }
            self.inner.during_call_hook(call).await
        })
    }

    fn post_call_success_hook<'call>(
        &'call self,
        mut call: SuccessCall<'call>,
    ) -> BoxFuture<'call, Result<JsonValue, ProxyHookError>> {
        let bucket = if call.data.contains_key("litellm_metadata") {
            "litellm_metadata"
        } else {
            "metadata"
        };
        let entry = call.data.entry(bucket.to_owned());
        let written = entry.or_insert_with(|| JsonValue::Object(JsonMap::new()));
        if let JsonValue::Object(fields) = written {
            fields.extend(self.metadata.clone());
        }
        if let Some(JsonValue::Object(hidden)) = call.response.get_mut("_hidden_params") {
            let id = hidden.get("model_id").cloned().unwrap_or(JsonValue::Null);
            let headers = JsonMap::from_iter([(String::from("x-hooked-model-id"), id)]);
            hidden.insert(
                String::from("additional_headers"),
                JsonValue::Object(headers),
            );
        }
        self.inner.post_call_success_hook(call)
    }

    fn post_call_failure_hook<'call>(
        &'call self,
        input: FailureHookInput<'call>,
    ) -> BoxFuture<'call, Option<HttpException>> {
        self.inner.post_call_failure_hook(input)
    }

    // a headers callback's call info, as _build_litellm_call_info reads it from the response's _hidden_params
    fn post_call_response_headers_hook<'call>(
        &'call self,
        call: HeadersCall<'call>,
    ) -> BoxFuture<'call, BTreeMap<String, String>> {
        let hidden = call
            .response
            .get("_hidden_params")
            .and_then(JsonValue::as_object);
        let fields = [
            ("model_id", "x-headers-model-id"),
            ("api_base", "x-headers-api-base"),
        ];
        let deployment: Vec<(String, String)> = fields
            .into_iter()
            .filter_map(|(field, header)| {
                let value = hidden?.get(field)?.as_str()?;
                Some((header.to_owned(), value.to_owned()))
            })
            .collect();
        let headers = self.inner.post_call_response_headers_hook(call);
        Box::pin(async move {
            let mut answered = headers.await;
            answered.extend(deployment);
            answered
        })
    }

    fn set_prompt_templates(&self, templates: Arc<dyn PromptTemplates>) {
        self.inner.set_prompt_templates(templates);
    }
}

#[tokio::test]
async fn image_post_call_hook_answers_the_hooks_body() {
    let test = proxy_logging().unwrap();
    let replaced: JsonValue = serde_json::from_str(r#"{"created": 2, "data": []}"#).unwrap();
    test.hooks.set_success(Ok(replaced));
    let adapter = hooks(&test, &TaskTracker::new());
    let port: &dyn ImageHooks = &adapter;
    let key = default_management_auth(None).unwrap();
    let mut data = object(r#"{"model": "dall-e-2"}"#);
    let mut hidden = object(r#"{"model_id": "dep-1"}"#);
    let sent = image_json(r#"{"created": 1, "data": []}"#);
    let answered = port
        .post_call_hook(&mut data, &key, (sent, &mut hidden), None)
        .await;
    assert_eq!(answered, Ok(image_json(r#"{"created": 2, "data": []}"#)));
    assert_eq!(test.hooks.calls().successes, 1);
    assert_eq!(data, object(r#"{"model": "dall-e-2"}"#));
    // the replacement carried no hidden params, so the route keeps its own
    assert_eq!(hidden, object(r#"{"model_id": "dep-1"}"#));
}

#[tokio::test]
async fn image_post_call_hook_drops_the_headers_its_hidden_params_no_longer_carry() {
    let test = proxy_logging().unwrap();
    let replaced = r#"{"created": 2, "data": [], "_hidden_params": {"model_id": "dep-1"}}"#;
    test.hooks.set_success(Ok(image_json(replaced)));
    let adapter = hooks(&test, &TaskTracker::new());
    let port: &dyn ImageHooks = &adapter;
    let key = default_management_auth(None).unwrap();
    let mut data = object(r#"{"model": "dall-e-2"}"#);
    let mut hidden = object(r#"{"model_id": "dep-1", "additional_headers": {"x-old": "1"}}"#);
    let sent = image_json(r#"{"created": 1, "data": []}"#);
    let answered = port
        .post_call_hook(&mut data, &key, (sent, &mut hidden), None)
        .await;
    assert_eq!(answered, Ok(image_json(r#"{"created": 2, "data": []}"#)));
    // hidden_params.get("additional_headers", {}) sends none once the hook's hidden params lack the key
    assert_eq!(hidden, object(r#"{"model_id": "dep-1"}"#));
}

#[tokio::test]
async fn image_post_call_hook_hands_the_hidden_params_and_keeps_the_data_edits() {
    let test = proxy_logging().unwrap();
    let writing = WritingHooks {
        wait_for_log: None,
        inner: Arc::clone(&test.hooks),
        metadata: object(r#"{"applied_guardrails": ["image-guard"]}"#),
    };
    install_hooks_service(&test.logging, Arc::new(writing));
    let adapter = hooks(&test, &TaskTracker::new());
    let port: &dyn ImageHooks = &adapter;
    let key = default_management_auth(None).unwrap();
    let mut data = object(r#"{"model": "dall-e-2"}"#);
    let mut hidden = object(r#"{"model_id": "dep-1", "additional_headers": {"x-old": "1"}}"#);
    let sent = image_json(r#"{"created": 1, "data": []}"#);
    let answered = port
        .post_call_hook(&mut data, &key, (sent, &mut hidden), None)
        .await;
    // the body leaves without the hidden params the hook was handed
    assert_eq!(answered, Ok(image_json(r#"{"created": 1, "data": []}"#)));
    let rewritten =
        r#"{"model_id": "dep-1", "additional_headers": {"x-hooked-model-id": "dep-1"}}"#;
    assert_eq!(hidden, object(rewritten));
    assert_eq!(
        data["metadata"],
        image_json(r#"{"applied_guardrails": ["image-guard"]}"#)
    );
}

#[tokio::test]
async fn image_post_call_refusal_is_the_answer() {
    let test = proxy_logging().unwrap();
    let refusal = ProxyHookError::Http {
        status: 400,
        detail: String::from("blocked"),
    };
    test.hooks.set_success(Err(refusal.clone()));
    let adapter = hooks(&test, &TaskTracker::new());
    let port: &dyn ImageHooks = &adapter;
    let key = default_management_auth(None).unwrap();
    let sent = image_json(r#"{"data": []}"#);
    let (mut data, mut hidden) = (JsonMap::new(), JsonMap::new());
    let answered = port
        .post_call_hook(&mut data, &key, (sent, &mut hidden), None)
        .await;
    assert_eq!(answered, Err(refusal));
}

#[tokio::test]
async fn image_headers_hook_answers_the_hooks_headers() {
    let test = proxy_logging().unwrap();
    test.hooks.set_headers(BTreeMap::from([(
        String::from("x-image-hook"),
        String::from("set"),
    )]));
    let adapter = hooks(&test, &TaskTracker::new());
    let port: &dyn ImageHooks = &adapter;
    let key = default_management_auth(None).unwrap();
    let response = image_json(r#"{"data": []}"#);
    let headers = port
        .headers_hook(&JsonMap::new(), &key, &response, &HeaderMap::new())
        .await;
    assert_eq!(headers["x-image-hook"].to_str().unwrap(), "set");
    assert_eq!(test.hooks.calls().headers, 1);
}

#[tokio::test]
async fn image_success_status_and_failure_reach_the_proxy_logging_once() {
    let test = proxy_logging().unwrap();
    let tasks = TaskTracker::new();
    let adapter = hooks(&test, &tasks);
    let port: &dyn ImageHooks = &adapter;
    port.success_status("image-call");
    tasks.close();
    tasks.wait().await;
    assert_eq!(
        test.statuses.statuses(),
        [(String::from("image-call"), RequestStatus::Success)]
    );
    let key = default_management_auth(None).unwrap();
    let error = ProxyHookError::Other(String::from("image refused"));
    port.failure(&JsonMap::new(), &key, &error).await;
    assert_eq!(test.hooks.calls().failures, 1);
    assert_eq!(test.hooks.handed_failures()[0].error, error);
}

#[tokio::test]
async fn rerank_never_records_a_failed_status_as_success() {
    let test = proxy_logging().unwrap();
    let tasks = TaskTracker::new();
    hooks(&test, &tasks)
        .update_request_status("failed", RequestStatus::Fail)
        .await;
    tasks.close();
    tasks.wait().await;
    assert!(test.statuses.statuses().is_empty());
}
