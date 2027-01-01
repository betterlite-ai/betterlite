#![cfg(test)]

mod support;

mod acompletion_attempt;
mod acompletion_error;
mod acompletion_route;
mod acompletion_stream;
mod applied_chains;
mod batch_helpers;
pub(crate) mod caller_selection;
mod completion_sync;
mod defaults_handling;
mod fallback_logging_single;
mod hidden_params;
pub(crate) mod logging_handle;
mod metadata;
mod prompt_calls;
mod stream_fallback_sync;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use self::caller_selection::team_caller;
use self::logging_handle::handle_counts;
use self::support::{
    Harness, bad_gateway, chat_request, chat_stream, chunk, deployment, json, lock, settings,
};
use super::ports::ApiBaseLookup;
use super::types::{AsyncAnswer, FallbackRun, SyncAnswer};
use crate::call_setup::correlation::CallOutcome;
use crate::call_wrapper::error::CallError;
use crate::call_wrapper::metadata::{MetadataUpdate, ResponseMetadataUpdater};
use crate::call_wrapper::response_headers::ResponseHeaders;
use crate::rag_query_call::pipeline::tests::logging_handle as request_handle;

pub(crate) struct TestLookup;

impl ApiBaseLookup for TestLookup {
    fn api_base(&self, _model: &str, litellm_params: &JsonObject) -> Option<String> {
        match litellm_params.get("api_base") {
            Some(Json::Text(base)) => Some(base.clone()),
            _ => None,
        }
    }
}

// update_response_metadata for the tests that read none of its keys
pub(crate) struct NoMetadata;

#[async_trait]
impl ResponseMetadataUpdater for NoMetadata {
    async fn update(&self, _hidden: Option<&mut JsonObject>, _update: MetadataUpdate<'_>) {}
}

// one chat call over the sync or async target, answering the body's or the stream's hidden params
async fn answer_hidden(harness: &Harness, outcome: CallOutcome, blocking: bool) -> JsonObject {
    let streaming = matches!(outcome, CallOutcome::ChatStream(_));
    let mut call = chat_request("group");
    call.insert(String::from("stream"), Json::Bool(streaming));
    let body = if blocking {
        lock(&harness.sync_target.queue).push_back(Ok(outcome));
        match harness.router.completion(call, None, None).await.unwrap() {
            SyncAnswer::Response(body) => body,
            SyncAnswer::Stream(stream) => return stream.hidden_params(),
        }
    } else {
        lock(&harness.async_target.queue).push_back(Ok(outcome));
        match harness.router.acompletion(call, None, None).await.unwrap() {
            AsyncAnswer::Response(body) => body,
            AsyncAnswer::Stream(stream) => return stream.hidden_params(),
        }
    };
    let Json::Object(fields) = body.as_ref() else {
        panic!("the answer is not an object")
    };
    let Some(Json::Object(hidden)) = fields.get("_hidden_params") else {
        panic!("the answer carries no hidden params")
    };
    hidden.clone()
}

#[tokio::test]
async fn provider_headers_reach_the_acompletion_caller_after_the_retry_stamps() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let headers: ResponseHeaders = [
        (String::from("x-request-id"), String::from("req-7")),
        (String::from("retry-after"), String::from("2")),
    ]
    .into_iter()
    .collect();
    let mut failed = CallError::from(bad_gateway("the provider is down"));
    failed.response_headers = Some(Box::new(headers.clone()));
    lock(&harness.async_target.queue).push_back(Err(failed));
    let error = harness
        .router
        .acompletion(chat_request("group"), None, None)
        .await
        .err()
        .expect("the provider fails");
    assert_eq!(error.num_retries, Some(3));
    assert_eq!(error.failed_deployment_id.as_deref(), Some("group"));
    assert_eq!(error.response_headers, Some(Box::new(headers)));
}

// the team of the key a recorded fallback run carries, None for a run without a caller
fn run_team(run: &FallbackRun) -> Option<&str> {
    run.caller.as_deref().and_then(team_id)
}

#[tokio::test]
async fn fallback_caller_of_acompletion_rides_the_fallback_run() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let caller = team_caller();
    harness
        .router
        .acompletion(chat_request("group"), None, Some(&caller))
        .await
        .expect("the fallback executor answers");
    let runs = lock(&harness.fallbacks.runs);
    assert_eq!(runs.len(), 1);
    assert_eq!(run_team(&runs[0]), Some("team-a"));
}

#[tokio::test]
async fn fallback_caller_of_completion_rides_the_blocking_run() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let caller = team_caller();
    harness
        .router
        .completion(chat_request("group"), None, Some(&caller))
        .await
        .expect("the blocking attempt answers");
    let runs = lock(&harness.fallbacks.sync_runs);
    assert_eq!(runs.len(), 1);
    assert_eq!(run_team(&runs[0]), Some("team-a"));
}

#[tokio::test]
async fn fallback_caller_of_a_stream_rides_the_takeover_run() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let caller = team_caller();
    lock(&harness.async_target.queue).push_back(Ok(chat_stream(vec![chunk("hi")])));
    harness
        .router
        .acompletion(chat_request("group"), None, Some(&caller))
        .await
        .expect("the stream answers");
    let takeovers = lock(&harness.streams.takeovers);
    assert_eq!(takeovers.len(), 1);
    assert_eq!(run_team(&takeovers[0].run), Some("team-a"));
}

#[tokio::test]
async fn fallback_caller_absent_stays_absent_whatever_the_body_names() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let mut call = chat_request("group");
    call.insert(
        String::from("metadata"),
        json(r#"{"user_api_key_auth":{"team_id":"team-wide"}}"#),
    );
    harness
        .router
        .acompletion(call, None, None)
        .await
        .expect("the fallback executor answers");
    let runs = lock(&harness.fallbacks.runs);
    assert_eq!(runs.len(), 1);
    assert!(runs[0].caller.is_none());
}

#[tokio::test]
async fn fallback_logging_acompletion_shares_the_request_handle() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let handle = request_handle();
    let router = &harness.router;
    router
        .acompletion(chat_request("group"), Some(&handle), None)
        .await
        .unwrap();
    router
        .acompletion(chat_request("group"), None, None)
        .await
        .unwrap();
    let handles = lock(&harness.fallbacks.handles);
    assert_eq!(handle_counts(&handles, &handle), (1, 1));
    assert!(handles[1].is_none());
}

#[tokio::test]
async fn fallback_logging_completion_shares_the_request_handle() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let handle = request_handle();
    harness
        .router
        .completion(chat_request("group"), Some(&handle), None)
        .await
        .unwrap();
    assert_eq!(
        handle_counts(&lock(&harness.fallbacks.handles), &handle),
        (1, 0)
    );
}
