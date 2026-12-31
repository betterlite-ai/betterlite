#![cfg(test)]

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::vec::IntoIter;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_router::chat_stream_fallback::ports::mid_stream_failure;
use betterlite_router::router_observations::logged::model_info_id;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor, GenericOutcome, GenericRequest, GenericStream,
};
use rstest::rstest;

use super::{
    EMBED_CONFIG, EMBEDDINGS, RouterCalls, assemble, completion_parts, fallback_config, installed,
    json_request, proxy_seam, sdk_call,
};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_completion::chat_target::tests::{Delivery, delivery};
use crate::state::ServerState;

const EMBEDDING: &str = "aembedding";

// what the stand-in saw during its own call: the arguments, the handle and the deployment already stamped on it
struct Sighting {
    args: RequestMap,
    handle: Option<LoggingHandle>,
    stamped: Option<Json>,
}

// an aembedding executor in the assembled list that answers the scripted failure, or an embedding
struct Inspecting {
    failure: Option<ErrorClass>,
    seen: Mutex<Vec<Sighting>>,
}

#[async_trait]
impl GenericCallExecutor for Inspecting {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let stamped = request.logging.as_ref().and_then(stamped_id);
        self.seen.lock().unwrap().push(Sighting {
            args: request.args,
            handle: request.logging,
            stamped,
        });
        match &self.failure {
            Some(class) => Err(GenericError::from(class.clone())),
            None => Ok(GenericOutcome::Json(
                serde_json::from_str(EMBEDDINGS).unwrap(),
            )),
        }
    }
}

// RouterCalls over the startup router, the stand-in in its list and a recording failure callback in the state's registry
fn calls_with(failure: Option<ErrorClass>) -> (RouterCalls, Arc<Inspecting>, Arc<Delivery>) {
    let state = installed(EMBED_CONFIG);
    let seen = delivery(&state);
    let assembled = completion_parts(&state).unwrap();
    let stand_in = Arc::new(Inspecting {
        failure,
        seen: Mutex::new(Vec::new()),
    });
    let listed: Arc<dyn GenericCallExecutor> = Arc::<Inspecting>::clone(&stand_in);
    let calls = assemble(
        &state,
        &proxy_seam(&state).unwrap(),
        assembled,
        vec![(String::from(EMBEDDING), listed)],
        sdk_call(&state),
    )
    .unwrap();
    (calls, stand_in, seen)
}

fn failing_calls() -> (RouterCalls, Arc<Inspecting>, Arc<Delivery>) {
    let failure = serde_json::from_str(
        r#"{"family":"rate_limit","context":{"message":"embedding failed","provider":"openai"},"category":"vendor_rate_limit","dimension":"requests"}"#,
    )
    .unwrap();
    calls_with(Some(failure))
}

fn embedding(args: RequestMap, logging: Option<LoggingHandle>) -> GenericRequest {
    GenericRequest {
        call_type: String::from(EMBEDDING),
        args,
        logging,
        caller: None,
    }
}

fn routed() -> RequestMap {
    json_request(r#"{"model":"embed","input":["hi"]}"#)
}

fn stamped_id(handle: &LoggingHandle) -> Option<Json> {
    let state = handle.state.lock().unwrap();
    match state.litellm_params.get("model_info") {
        Some(Json::Object(info)) => info.get("id").cloned(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    }
}

fn embed_id(id: &str) -> Option<Json> {
    Some(Json::Text(id.to_owned()))
}

// the async and the sync failure callbacks the state's registry delivered
fn logged(seen: &Delivery) -> (usize, usize) {
    let asynchronous = seen.asynchronous.lock().unwrap().len();
    (asynchronous, seen.sync.lock().unwrap().len())
}

// the executor got the caller's own handle, with the picked deployment stamped before it ran
fn assert_reached_stamped(stand_in: &Inspecting, handle: &LoggingHandle, id: &str) {
    let sightings = stand_in.seen.lock().unwrap();
    let last = sightings.last().unwrap();
    let given = last.handle.as_ref().unwrap();
    assert!(Arc::ptr_eq(&given.state, &handle.state));
    assert_eq!(last.stamped, embed_id(id));
}

#[tokio::test]
async fn a_failed_attempt_stamps_its_deployment_and_logs_once() {
    let (calls, stand_in, seen) = failing_calls();
    let handle = logging(0.0);
    let request = embedding(routed(), Some(handle.clone()));
    let Err(error) = calls.generic.generic_call(request).await else {
        panic!("the stand-in failed this attempt");
    };
    assert_eq!(class_message(&error.class()), "embedding failed");
    assert_eq!(stand_in.seen.lock().unwrap().len(), 1);
    assert_reached_stamped(&stand_in, &handle, "embed-one");
    // aembedding marks the object async, so the sync custom loggers are skipped
    assert_eq!(logged(&seen), (1, 0));
    let events = seen.asynchronous.lock().unwrap();
    let failed = &events[0];
    assert_eq!(failed.model_id.as_deref(), Some("embed-one"));
    assert_eq!(failed.custom_llm_provider.as_deref(), Some("openai"));
    let information = failed.error_information.as_ref().unwrap();
    assert_eq!(
        information.error_class.as_ref().unwrap().as_deref(),
        Some("RateLimitError")
    );
    assert_eq!(
        information.error_code.as_ref().unwrap().as_deref(),
        Some("429")
    );
    let message = information
        .error_message
        .as_ref()
        .unwrap()
        .as_deref()
        .unwrap();
    assert!(message.contains("embedding failed"), "{message}");
    let model = handle.state.lock().unwrap().model.clone();
    assert!(model.contains("text-embedding-3-small"), "{model}");
}

#[tokio::test]
async fn a_successful_attempt_reaches_its_executor_already_stamped() {
    let (calls, stand_in, seen) = calls_with(None);
    let handle = logging(0.0);
    let request = embedding(routed(), Some(handle.clone()));
    let Ok(GenericOutcome::Json(_)) = calls.generic.generic_call(request).await else {
        panic!("the stand-in answered an embedding");
    };
    assert_reached_stamped(&stand_in, &handle, "embed-one");
    assert_eq!(logged(&seen), (0, 0));
}

#[tokio::test]
async fn a_retry_on_the_same_handle_stamps_its_deployment_and_logs_nothing_more() {
    let (calls, stand_in, seen) = failing_calls();
    let handle = logging(0.0);
    let first = embedding(routed(), Some(handle.clone()));
    let Err(_) = calls.generic.generic_call(first).await else {
        panic!("the stand-in failed the first attempt");
    };
    let mut retried = stand_in.seen.lock().unwrap()[0].args.clone();
    let other = json_request(r#"{"id":"embed-two"}"#);
    retried.insert(String::from("model_info"), Json::Object(other));
    let wrapped = calls.call_types.executors.executor(EMBEDDING).unwrap();
    let Err(_) = wrapped.call(embedding(retried, Some(handle.clone()))).await else {
        panic!("the stand-in failed the retry");
    };
    assert_eq!(stand_in.seen.lock().unwrap().len(), 2);
    assert_reached_stamped(&stand_in, &handle, "embed-two");
    assert_eq!(logged(&seen), (1, 0));
}

#[tokio::test]
async fn a_request_without_a_handle_reaches_its_executor_and_logs_nothing() {
    let (calls, stand_in, seen) = failing_calls();
    let Err(_) = calls.generic.generic_call(embedding(routed(), None)).await else {
        panic!("the stand-in failed this attempt");
    };
    let sightings = stand_in.seen.lock().unwrap();
    assert_eq!(sightings.len(), 1);
    assert!(sightings[0].handle.is_none());
    assert!(sightings[0].args.contains_key("model_info"));
    assert_eq!(logged(&seen), (0, 0));
}

#[tokio::test]
async fn a_stamp_that_fails_never_reaches_the_executor() {
    let (calls, stand_in, seen) = failing_calls();
    let handle = logging(0.0);
    let wrapped = calls.call_types.executors.executor(EMBEDDING).unwrap();
    let args = json_request(r#"{"model":true,"input":["hi"]}"#);
    let Err(error) = wrapped.call(embedding(args, Some(handle.clone()))).await else {
        panic!("a model that is no text was stamped");
    };
    assert_eq!(
        class_message(&error.class()),
        "the model value must be a string"
    );
    assert!(stand_in.seen.lock().unwrap().is_empty());
    assert_eq!(logged(&seen), (0, 0));
    assert_eq!(handle.state.lock().unwrap().model, "gpt-4o");
}

const PARTIAL: &[u8] = br#"{"type":"partial"}"#;
const RESUMED: &[u8] = br#"{"type":"resumed"}"#;

struct ResponseEvents(IntoIter<Result<Vec<u8>, GenericError>>);

#[async_trait]
impl GenericStream for ResponseEvents {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        self.0.next().transpose()
    }

    async fn close(&mut self) {}

    fn hidden_params(&self) -> HiddenParams {
        HiddenParams::new()
    }

    fn has_buffered_provider_output(&self) -> bool {
        false
    }

    fn chunks(&self) -> Option<Vec<Json>> {
        None
    }

    fn messages(&self) -> Option<Vec<Json>> {
        None
    }

    fn model(&self) -> Option<String> {
        None
    }
}

#[derive(Default)]
struct ResponseAttempts(Mutex<Vec<String>>);

#[async_trait]
impl GenericCallExecutor for ResponseAttempts {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let id = model_info_id(&request.args).unwrap();
        self.0.lock().unwrap().push(id.to_owned());
        let events = match id {
            "primary-one" => {
                let failure = mid_stream_failure(
                    plain_error("interrupted"),
                    "partial".to_owned(),
                    false,
                    "primary",
                    Some("openai"),
                );
                vec![Ok(PARTIAL.to_vec()), Err(GenericError::from(failure.class))]
            }
            "backup-one" => {
                assert!(matches!(request.args.get("input"), Some(Json::List(_))));
                vec![Ok(RESUMED.to_vec())]
            }
            other => panic!("unexpected deployment {other}"),
        };
        Ok(GenericOutcome::Stream(Box::new(ResponseEvents(
            events.into_iter(),
        ))))
    }
}

fn stream_request(key: &str) -> GenericRequest {
    let fields = serde_json::from_str(key).unwrap();
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    GenericRequest {
        call_type: "aresponses".to_owned(),
        args: json_request(r#"{"model":"primary","input":"hello","stream":true}"#),
        logging: Some(logging(0.0)),
        caller: Some(Arc::new(caller)),
    }
}

fn response_calls(state: &Arc<ServerState>) -> (RouterCalls, Arc<ResponseAttempts>) {
    let attempts = Arc::new(ResponseAttempts::default());
    let executor: Arc<dyn GenericCallExecutor> = Arc::<ResponseAttempts>::clone(&attempts);
    let calls = assemble(
        state,
        &proxy_seam(state).unwrap(),
        completion_parts(state).unwrap(),
        vec![("aresponses".to_owned(), executor)],
        sdk_call(state),
    )
    .unwrap();
    (calls, attempts)
}

#[rstest]
#[case::denied(r#"{"token":"narrow","models":["primary"]}"#, false)]
#[case::over_budget(
    r#"{"token":"spent","models":["primary","backup"],"max_budget":1,"spend":2}"#,
    false
)]
#[case::allowed(r#"{"token":"wide","models":["primary","backup"]}"#, true)]
#[tokio::test]
async fn responses_stream_recovery_checks_the_authenticated_caller(
    #[case] key: &str,
    #[case] allowed: bool,
) {
    let address = SocketAddr::from(([127, 0, 0, 1], 1));
    let mut config = fallback_config(["openai/gpt-4o", "openai/gpt-4o-mini"], address, address);
    config.push_str(
        "general_settings: {enforce_fallback_model_access: true, enforce_fallback_budget: true}\n",
    );
    let state = installed(&config);
    let (calls, attempts) = response_calls(&state);
    let outcome = calls
        .call_types
        .call_with(stream_request(key))
        .await
        .unwrap();
    let GenericOutcome::Stream(mut stream) = outcome else {
        panic!("expected a Responses stream");
    };
    assert_eq!(stream.next_chunk().await.unwrap().as_deref(), Some(PARTIAL));
    assert_eq!(attempts.0.lock().unwrap().as_slice(), ["primary-one"]);
    let next = stream.next_chunk().await;
    if allowed {
        assert_eq!(next.unwrap().as_deref(), Some(RESUMED));
        assert_eq!(
            attempts.0.lock().unwrap().as_slice(),
            ["primary-one", "backup-one"]
        );
    } else {
        let error = next.unwrap_err();
        assert!(class_message(&error.class()).contains("interrupted"));
        assert_eq!(attempts.0.lock().unwrap().as_slice(), ["primary-one"]);
    }
    stream.close().await;
}
