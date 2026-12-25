#![cfg(test)]

use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_error::error::class_message;
use betterlite_logging::logging_failure::deployment::{
    DeploymentFailureEvent, DeploymentFailureListener,
};
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use chrono::Utc;
use indexmap::IndexMap;

use super::AttemptLogging;
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::failure_logging::FailureExit;
use crate::proxy_logging::failure_ports::runtime::{FailureRuntime, failure_runtime};
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

// the kwargs an embedding attempt hands its executor once _update_kwargs_with_deployment merged the pick in
const ATTEMPT: &str = r#"{"model":"openai/text-embedding-3-small","api_base":"http://127.0.0.1:1/v1","input":["hi"],"model_info":{"id":"embed-one"},"metadata":{"model_group":"embed","deployment":"openai/text-embedding-3-small"}}"#;

// what the listener heard of one failed call: the stamped model_info.id and the provider headers on its exception
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Heard {
    pub(crate) id: Option<Json>,
    pub(crate) headers: Option<IndexMap<String, String>>,
}

// Router.deployment_callback_on_failure's seat, recording each failed call it hears
#[derive(Default)]
pub(crate) struct SeenDeployments {
    heard: Mutex<Vec<Heard>>,
}

impl SeenDeployments {
    pub(crate) fn heard(&self) -> Vec<Heard> {
        self.heard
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
        let headers = event.exception.litellm_response_headers.clone();
        self.heard
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Heard { id, headers });
    }
}

// the server's failure exit with the recording listener in the router's seat of its runtime
pub(crate) fn recording(server: &ServerState) -> (Arc<AttemptLogging>, Arc<SeenDeployments>) {
    let seen = Arc::new(SeenDeployments::default());
    let listener: Arc<dyn DeploymentFailureListener> = Arc::<SeenDeployments>::clone(&seen);
    let runtime = FailureRuntime {
        listeners: vec![listener],
        ..failure_runtime(server).unwrap()
    };
    let exit = FailureExit {
        runtime: Arc::new(runtime),
        ..FailureExit::for_server(server).unwrap()
    };
    let attempts = Arc::new(AttemptLogging {
        exit: Arc::new(exit),
    });
    (attempts, seen)
}

fn attempt() -> RequestMap {
    serde_json::from_str(ATTEMPT).unwrap()
}

#[test]
fn stamp_writes_the_picked_deployment_onto_the_state() {
    let (attempts, _) = recording(&state_for(&empty_config()));
    let handle = logging(0.0);
    let request = attempt();
    let before = Utc::now().fixed_offset();
    let started = attempts.stamp(&handle, &request).unwrap();
    assert!(started >= before, "{started} {before}");
    let state = handle.state.lock().unwrap();
    assert_eq!(state.model, "openai/text-embedding-3-small");
    let written = &state.litellm_params;
    assert_eq!(written.get("model_info"), request.get("model_info"));
    assert_eq!(written.get("metadata"), request.get("metadata"));
    assert_eq!(written.get("api_base"), request.get("api_base"));
    assert_eq!(written.get("input"), None);
}

#[test]
fn stamp_without_a_text_model_leaves_the_state_alone() {
    let (attempts, _) = recording(&state_for(&empty_config()));
    let handle = logging(0.0);
    let before = handle.state.lock().unwrap().litellm_params.clone();
    let mut request = attempt();
    request.shift_remove("model");
    let class = attempts.stamp(&handle, &request).unwrap_err();
    assert_eq!(class_message(&class), "the model value must be a string");
    assert_eq!(handle.state.lock().unwrap().litellm_params, before);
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
    let logged = vec![Heard {
        id: Some(Json::Text(String::from("embed-one"))),
        headers: Some(IndexMap::from([pair])),
    }];
    assert_eq!(seen.heard(), logged);
    attempts.failed(&handle, &class, None, started).await;
    assert_eq!(seen.heard(), logged);
}
