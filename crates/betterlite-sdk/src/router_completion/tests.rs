#![cfg(test)]

mod support;

mod acompletion_attempt;
mod acompletion_error;
mod acompletion_route;
mod acompletion_stream;
mod applied_chains;
mod batch_helpers;
mod completion_sync;
mod defaults_handling;
mod hidden_params;
mod metadata;
mod prompt_calls;
mod stream_fallback_sync;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use self::support::{Harness, bad_gateway, chat_request, deployment, lock, settings};
use super::ports::ApiBaseLookup;
use crate::call_wrapper::error::CallError;
use crate::call_wrapper::metadata::{MetadataUpdate, ResponseMetadataUpdater};
use crate::call_wrapper::response_headers::ResponseHeaders;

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
        .acompletion(chat_request("group"))
        .await
        .err()
        .expect("the provider fails");
    assert_eq!(error.num_retries, Some(3));
    assert_eq!(error.failed_deployment_id.as_deref(), Some("group"));
    assert_eq!(error.response_headers, Some(Box::new(headers)));
}
