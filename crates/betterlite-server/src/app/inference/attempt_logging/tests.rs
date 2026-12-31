#![cfg(test)]

use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_error::error::{ErrorClass, ErrorContext, class_message};
use betterlite_logging::logging_failure::deployment::{
    DeploymentFailureEvent, DeploymentFailureListener,
};
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_logging::logging_pre_post::masking::mask_api_base;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use chrono::Utc;
use indexmap::IndexMap;
use rstest::rstest;

use super::{AttemptLogging, exception_facts};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::failure_logging::FailureExit;
use crate::proxy_logging::failure_ports::runtime::failure_runtime;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

// the kwargs an embedding attempt hands its executor once _update_kwargs_with_deployment merged the pick in
const ATTEMPT: &str = r#"{"model":"openai/text-embedding-3-small","api_base":"http://127.0.0.1:1/v1","input":["hi"],"model_info":{"id":"embed-one"},"metadata":{"model_group":"embed","deployment":"openai/text-embedding-3-small"}}"#;

// what Router.deployment_callback_on_failure heard of one failed call: the stamped model_info.id and the exception
#[derive(Clone)]
pub(crate) struct Heard {
    pub(crate) id: Option<Json>,
    pub(crate) exception: ExceptionFacts,
}

#[derive(Default)]
pub(crate) struct SeenDeployments(Mutex<Vec<Heard>>);

impl SeenDeployments {
    pub(crate) fn heard(&self) -> Vec<Heard> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl DeploymentFailureListener for SeenDeployments {
    async fn deployment_failed(&self, event: &DeploymentFailureEvent<'_>) {
        let id = match event.state.litellm_params.get("model_info") {
            Some(Json::Object(info)) => info.get("id").cloned(),
            Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
            | None => None,
        };
        let exception = event.exception.clone();
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Heard { id, exception });
    }
}

// the server's attempt step with a recording listener beside the router's in its failure runtime
pub(crate) fn recording(server: &ServerState) -> (Arc<AttemptLogging>, Arc<SeenDeployments>) {
    let seen = Arc::new(SeenDeployments::default());
    let mut runtime = failure_runtime(server).unwrap();
    runtime.listeners.push(Arc::<SeenDeployments>::clone(&seen));
    let exit = FailureExit {
        runtime: Arc::new(runtime),
        proxy_logging: Arc::clone(&server.shared.proxy_logging),
        costs: None,
    };
    let attempts = Arc::new(AttemptLogging {
        exit: Arc::new(exit),
    });
    (attempts, seen)
}

fn attempt() -> RequestMap {
    serde_json::from_str(ATTEMPT).unwrap()
}

fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

#[test]
fn stamp_writes_the_picked_deployment_onto_the_state() {
    let (attempts, _) = recording(&state_for(&empty_config()));
    let handle = logging(0.0);
    let request = attempt();
    let before = Utc::now().fixed_offset();
    let started = attempts.stamp(&handle, &request).unwrap();
    assert!(started >= before, "{started} {before}");
    assert!(started <= Utc::now().fixed_offset(), "{started}");
    let state = handle.state.lock().unwrap();
    assert_eq!(state.model, "openai/text-embedding-3-small");
    let written = &state.litellm_params;
    assert_eq!(written.get("model_info"), request.get("model_info"));
    let Some(Json::Object(metadata)) = written.get("metadata") else {
        panic!("the attempt's metadata is not written");
    };
    assert_eq!(metadata.get("model_group"), Some(&text("embed")));
    let deployment = text("openai/text-embedding-3-small");
    assert_eq!(metadata.get("deployment"), Some(&deployment));
    let base = mask_api_base("http://127.0.0.1:1/v1");
    assert_eq!(written.get("api_base"), Some(&Json::Text(base)));
    assert_eq!(written.get("input"), None);
}

#[rstest]
#[case::absent(None)]
#[case::null(Some(Json::Null))]
fn stamp_without_a_model_leaves_the_state_alone(#[case] model: Option<Json>) {
    let (attempts, _) = recording(&state_for(&empty_config()));
    let handle = logging(0.0);
    let before = handle.state.lock().unwrap().litellm_params.clone();
    let mut request = attempt();
    request.shift_remove("model");
    if let Some(value) = model {
        request.insert("model".to_owned(), value);
    }
    attempts.stamp(&handle, &request).unwrap();
    assert_eq!(handle.state.lock().unwrap().litellm_params, before);
    assert_eq!(handle.state.lock().unwrap().model, "gpt-4o");
}

#[test]
fn stamp_with_a_model_that_is_no_text_fails() {
    let (attempts, _) = recording(&state_for(&empty_config()));
    let handle = logging(0.0);
    let mut request = attempt();
    request.insert("model".to_owned(), Json::Bool(true));
    let error = attempts.stamp(&handle, &request).unwrap_err();
    assert_eq!(
        class_message(&error.class),
        "the model value must be a string"
    );
    assert_eq!(handle.state.lock().unwrap().model, "gpt-4o");
}

#[tokio::test]
async fn failed_logs_once_with_the_stamped_model_info_and_the_provider_headers() {
    let (attempts, seen) = recording(&state_for(&empty_config()));
    let handle = logging(0.0);
    let started = attempts.stamp(&handle, &attempt()).unwrap();
    let class = plain_error("upstream broke");
    let pair = (String::from("x-request-id"), String::from("req-7"));
    let headers: ResponseHeaders = [pair.clone()].into_iter().collect();
    attempts
        .failed(&handle, &class, Some(&headers), started)
        .await;
    let heard = seen.heard();
    assert_eq!(heard.len(), 1);
    assert_eq!(heard[0].id, Some(text("embed-one")));
    let logged = heard[0].exception.litellm_response_headers.clone();
    assert_eq!(logged, Some(IndexMap::from([pair])));
    attempts.failed(&handle, &class, None, started).await;
    assert_eq!(seen.heard().len(), 1);
}

fn provider_class(provider: &str) -> ErrorClass {
    ErrorClass::InternalServer(Box::new(ErrorContext {
        message: String::from("broke"),
        model: None,
        provider: Some(provider.to_owned()),
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    }))
}

#[rstest]
#[case::none_in_the_class(plain_error("broke"), Some("openai"), Some("openai"))]
#[case::empty_in_the_class(provider_class(""), Some("openai"), Some("openai"))]
#[case::kept_from_the_class(provider_class("azure"), Some("openai"), Some("azure"))]
#[case::none_anywhere(plain_error("broke"), None, None)]
#[tokio::test]
async fn failed_takes_the_provider_from_the_state_when_the_class_has_none(
    #[case] class: ErrorClass,
    #[case] on_state: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let (attempts, seen) = recording(&state_for(&empty_config()));
    let handle = logging(0.0);
    let started = attempts.stamp(&handle, &attempt()).unwrap();
    handle.state.lock().unwrap().custom_llm_provider = on_state.map(str::to_owned);
    attempts.failed(&handle, &class, None, started).await;
    let heard = seen.heard();
    assert_eq!(heard[0].exception.llm_provider.as_deref(), expected);
}

#[rstest]
#[case::requests("vendor_rate_limit", "requests")]
#[case::tokens("vendor_batch_rate_limit", "tokens")]
#[case::concurrent_requests("litellm_rate_limit", "concurrent_requests")]
#[case::budget("litellm_batch_rate_limit", "budget")]
#[case::max_iterations("litellm_rate_limit", "max_iterations")]
fn failure_facts_keep_the_rate_limit_dimension(#[case] category: &str, #[case] dimension: &str) {
    let class: ErrorClass = serde_json::from_str(&format!(
        r#"{{"family":"rate_limit","context":{{"message":"limited","provider":"openai"}},"category":"{category}","dimension":"{dimension}"}}"#
    )).unwrap();
    let facts = exception_facts(&class, None);
    assert_eq!(facts.code.as_deref(), Some("429"));
    assert_eq!(facts.llm_provider.as_deref(), Some("openai"));
    assert_eq!(facts.category.as_deref(), Some(category));
    assert_eq!(facts.rate_limit_type.as_deref(), Some(dimension));
    assert_eq!(facts.litellm_response_headers, None);
}
