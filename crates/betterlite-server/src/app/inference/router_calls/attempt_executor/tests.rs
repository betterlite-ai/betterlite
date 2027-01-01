#![cfg(test)]

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::vec::IntoIter;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_router::chat_stream_fallback::ports::mid_stream_failure;
use betterlite_router::router_observations::counter::CounterSink as _;
use betterlite_router::router_observations::keys::usage_keys;
use betterlite_router::router_observations::logged::model_info_id;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor, GenericOutcome, GenericRequest, GenericStream,
};
use chrono::Utc;
use rstest::rstest;

use super::{
    EMBED_CONFIG, EMBEDDINGS, RouterCalls, assemble, completion_parts, fallback_config, installed,
    json_request, proxy_seam, sdk_call,
};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_completion::chat_target::tests::{Delivery, delivery};
use crate::state::ServerState;

const EMBEDDING: &str = "aembedding";
const RESPONSES: &str = "aresponses";

// what the stand-in saw during its own call: the arguments, the handle and the deployment already stamped on it
struct Sighting {
    args: RequestMap,
    handle: Option<LoggingHandle>,
    stamped: Option<String>,
}

enum Reply {
    Failure(ErrorClass),
    Embedding,
    Responses,
}

struct Inspecting {
    reply: Reply,
    seen: Mutex<Vec<Sighting>>,
}

#[async_trait]
impl GenericCallExecutor for Inspecting {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let stamped = request.logging.as_ref().and_then(|handle| {
            let state = handle.state.lock().unwrap();
            model_info_id(&state.litellm_params).map(str::to_owned)
        });
        let outcome = match &self.reply {
            Reply::Failure(class) => Err(GenericError::from(class.clone())),
            Reply::Embedding => Ok(GenericOutcome::Json(
                serde_json::from_str(EMBEDDINGS).unwrap(),
            )),
            Reply::Responses => Ok(response_stream(&request.args)),
        };
        self.seen.lock().unwrap().push(Sighting {
            args: request.args,
            handle: request.logging,
            stamped,
        });
        outcome
    }
}

fn inspecting_calls(
    state: &Arc<ServerState>,
    name: &str,
    reply: Reply,
) -> (RouterCalls, Arc<Inspecting>) {
    let stand_in = Arc::new(Inspecting {
        reply,
        seen: Mutex::new(Vec::new()),
    });
    let listed: Arc<dyn GenericCallExecutor> = Arc::<Inspecting>::clone(&stand_in);
    let calls = assemble(
        state,
        &proxy_seam(state).unwrap(),
        completion_parts(state).unwrap(),
        vec![(name.to_owned(), listed)],
        sdk_call(state),
    )
    .unwrap();
    (calls, stand_in)
}

fn calls_with(failure: Option<ErrorClass>) -> (RouterCalls, Arc<Inspecting>, Arc<Delivery>) {
    let state = installed(EMBED_CONFIG);
    let seen = delivery(&state);
    let reply = failure.map_or(Reply::Embedding, Reply::Failure);
    let (calls, stand_in) = inspecting_calls(&state, EMBEDDING, reply);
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

fn logged_request(name: &str, args: &str) -> GenericRequest {
    let handle = logging(0.0);
    name.clone_into(&mut handle.state.lock().unwrap().call_type);
    GenericRequest {
        call_type: name.to_owned(),
        args: json_request(args),
        logging: Some(handle),
        caller: None,
    }
}

// the async and the sync failure callbacks the state's registry delivered
fn logged(seen: &Delivery) -> (usize, usize) {
    let asynchronous = seen.asynchronous.lock().unwrap().len();
    (asynchronous, seen.sync.lock().unwrap().len())
}

// A later attempt overwrites the shared state, so compare the stamp captured at each dispatch.
fn assert_reached_stamped(stand_in: &Inspecting, handle: &LoggingHandle, expected: &[&str]) {
    let sightings = stand_in.seen.lock().unwrap();
    assert_eq!(sightings.len(), expected.len());
    for (sighting, &id) in sightings.iter().zip(expected) {
        let given = sighting.handle.as_ref().unwrap();
        assert!(Arc::ptr_eq(&given.state, &handle.state));
        assert_eq!(model_info_id(&sighting.args), Some(id));
        assert_eq!(sighting.stamped.as_deref(), Some(id));
    }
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
    assert_reached_stamped(&stand_in, &handle, &["embed-one"]);
    // aembedding marks the object async, so the sync custom loggers are skipped
    assert_eq!(logged(&seen), (1, 0));
    let events = seen.asynchronous.lock().unwrap();
    let failed = &events[0].payload;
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
    assert_reached_stamped(&stand_in, &handle, &["embed-one"]);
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
    assert_reached_stamped(&stand_in, &handle, &["embed-one", "embed-two"]);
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

#[rstest]
#[case::translated_completion("aadapter_completion", 0)]
#[case::transcription("atranscription", 1)]
#[tokio::test]
async fn failed_attempt_delivers_the_call_types_custom_callbacks(
    #[case] name: &str,
    #[case] sync_count: usize,
) {
    let state = installed(EMBED_CONFIG);
    let seen = delivery(&state);
    let reply = Reply::Failure(plain_error("provider failed"));
    let (calls, attempts) = inspecting_calls(&state, name, reply);
    let wrapped = calls.call_types.executors.executor(name).unwrap();
    let request = logged_request(
        name,
        r#"{"model":"openai/gpt-4o","model_info":{"id":"dep-one"}}"#,
    );
    let Err(error) = wrapped.call(request).await else {
        panic!("the provider failed");
    };
    assert_eq!(class_message(&error.class()), "provider failed");
    assert_eq!(attempts.seen.lock().unwrap().len(), 1);
    assert_eq!(logged(&seen), (1, sync_count));
}

#[rstest]
#[case::create("avector_store_create")]
#[case::update("avector_store_update")]
#[case::blocking_create("vector_store_create")]
#[case::blocking_update("vector_store_update")]
#[tokio::test]
async fn vector_store_failure_logs_the_router_alias_and_preserves_provider_metadata(
    #[case] name: &str,
) {
    let state = installed(EMBED_CONFIG);
    let seen = delivery(&state);
    let reply = Reply::Failure(plain_error("store failed"));
    let (calls, attempts) = inspecting_calls(&state, name, reply);
    let request = logged_request(
        name,
        r#"{"name":"docs","custom_llm_provider":"openai",
        "metadata":{"user_api_key_alias":"provider"},
        "litellm_metadata":{"user_api_key_alias":"router"}}"#,
    );
    let Err(error) = calls.call_types.call_with(request).await else {
        panic!("the vector store call failed");
    };
    assert_eq!(class_message(&error.class()), "store failed");
    let calls_seen = attempts.seen.lock().unwrap();
    assert_eq!(calls_seen.len(), 1);
    let provider = json_request(r#"{"user_api_key_alias":"provider"}"#);
    assert_eq!(
        calls_seen[0].args.get("metadata"),
        Some(&Json::Object(provider))
    );
    let events = seen.asynchronous.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].litellm_metadata.get("user_api_key_alias"),
        Some(&Json::Text("router".to_owned()))
    );
    assert_eq!(
        events[0].payload.metadata.user_api_key_alias.as_deref(),
        Some("router")
    );
}

#[rstest]
#[case::create(
    "avector_store_create",
    r#"{"name":"docs","metadata":{"user_api_key_alias":"provider"}}"#
)]
#[case::update(
    "avector_store_update",
    r#"{"vector_store_id":"vs-1","metadata":{"user_api_key_alias":"provider"}}"#
)]
#[case::no_provider_metadata("avector_store_create", r#"{"name":"docs"}"#)]
#[case::null_router_metadata("avector_store_update", r#"{"vector_store_id":"vs-1","metadata":{"user_api_key_alias":"provider"},"litellm_metadata":null}"#)]
#[case::blocking_create("vector_store_create", r#"{"name":"docs","metadata":null}"#)]
#[case::blocking_update("vector_store_update", r#"{"vector_store_id":"vs-1"}"#)]
#[tokio::test]
async fn vector_store_failure_keeps_authenticated_metadata_without_router_metadata(
    #[case] name: &str,
    #[case] args: &str,
) {
    let state = installed(EMBED_CONFIG);
    let seen = delivery(&state);
    let reply = Reply::Failure(plain_error("store failed"));
    let (calls, attempts) = inspecting_calls(&state, name, reply);
    let request = logged_request(name, args);
    let handle = request.logging.as_ref().unwrap();
    let auth = json_request(
        r#"{"user_api_key_alias":"authenticated","api_base":"https://auth.test/v1?key=hidden1234"}"#,
    );
    handle
        .state
        .lock()
        .unwrap()
        .litellm_params
        .insert("metadata".to_owned(), Json::Object(auth));
    let Err(error) = calls.call_types.call_with(request).await else {
        panic!("the vector store call failed");
    };
    assert_eq!(class_message(&error.class()), "store failed");
    assert_eq!(attempts.seen.lock().unwrap()[0].args, json_request(args));
    let events = seen.asynchronous.lock().unwrap();
    let [event] = events.as_slice() else {
        panic!("expected one asynchronous failure callback");
    };
    let expected = json_request(
        r#"{"user_api_key_alias":"authenticated","api_base":"https://auth.test/v1?key=*****"}"#,
    );
    assert_eq!(event.litellm_metadata.as_ref(), &expected);
    assert_eq!(
        event.payload.metadata.user_api_key_alias.as_deref(),
        Some("authenticated")
    );
}

#[tokio::test]
async fn failed_responses_attempt_counts_rpm_for_the_selected_deployment() {
    let state = installed(
        "model_list:
  - model_name: responses
    model_info: {id: resp-one}
    litellm_params: {model: openai/gpt-4o, api_key: deployment-key}
router_settings: {num_retries: 0}
",
    );
    let reply = Reply::Failure(plain_error("responses failed"));
    let (calls, attempts) = inspecting_calls(&state, RESPONSES, reply);
    let request = logged_request(
        RESPONSES,
        r#"{"model":"responses","input":"hello",
        "metadata":{"model_group":"caller","deployment":"wrong"},
        "litellm_metadata":{"user_api_key_alias":"router"}}"#,
    );
    let handle = request.logging.clone().unwrap();
    let before = Utc::now();
    let Err(_) = calls.call_types.call_with(request).await else {
        panic!("the Responses call failed");
    };
    let after = Utc::now();
    assert_reached_stamped(&attempts, &handle, &["resp-one"]);
    let counters = &state.token_limits.as_ref().unwrap().counters;
    // The listener stamps its own UTC minute, which can roll over during dispatch.
    let usage = |model| {
        counters
            .read(&usage_keys("resp-one", model, before).rpm)
            .or_else(|| counters.read(&usage_keys("resp-one", model, after).rpm))
    };
    assert_eq!(usage("openai/gpt-4o"), Some(1));
    assert_eq!(usage("wrong"), None);
    assert_eq!(usage("None"), None);
}

#[rstest]
#[case::metadata(EMBEDDING, "http://metadata.test/v1?key=*****")]
#[case::litellm_metadata(RESPONSES, "http://router.test/v1?key=*****")]
#[tokio::test]
async fn passthrough_failure_masks_query_keys_in_the_payload_and_callback_metadata(
    #[case] name: &str,
    #[case] masked: &str,
) {
    let state = installed(EMBED_CONFIG);
    let seen = delivery(&state);
    let reply = Reply::Failure(plain_error("passthrough failed"));
    let (calls, attempts) = inspecting_calls(&state, name, reply);
    let request = logged_request(
        name,
        r#"{"model":"unrouted","passthrough_on_no_deployment":true,
        "api_base":"http://provider.test/v1?key=hidden1234",
        "metadata":{"api_base":"http://metadata.test/v1?key=hidden5678"},
        "litellm_metadata":{"api_base":"http://router.test/v1?key=hidden9012"}}"#,
    );
    let Err(_) = calls.generic.generic_call(request).await else {
        panic!("the passthrough call failed");
    };
    let calls_seen = attempts.seen.lock().unwrap();
    assert_eq!(calls_seen.len(), 1);
    assert!(!calls_seen[0].args.contains_key("model_info"));
    assert_eq!(logged(&seen), (1, 0));
    let events = seen.asynchronous.lock().unwrap();
    let event = &events[0];
    assert_eq!(event.payload.api_base, "http://provider.test/v1?key=*****");
    assert_eq!(
        event.litellm_metadata.get("api_base"),
        Some(&Json::Text(masked.to_owned()))
    );
    let recorded = (event.payload.as_ref(), event.litellm_metadata.as_ref());
    let encoded = serde_json::to_string(&recorded).unwrap();
    assert!(!encoded.contains("hidden1234"));
    assert!(!encoded.contains("hidden5678"));
    assert!(!encoded.contains("hidden9012"));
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

fn response_stream(args: &RequestMap) -> GenericOutcome {
    let events = match model_info_id(args).unwrap() {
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
            assert!(matches!(args.get("input"), Some(Json::List(_))));
            vec![Ok(RESUMED.to_vec())]
        }
        other => panic!("unexpected deployment {other}"),
    };
    GenericOutcome::Stream(Box::new(ResponseEvents(events.into_iter())))
}

fn stream_request(key: &str, handle: &LoggingHandle) -> GenericRequest {
    let fields = serde_json::from_str(key).unwrap();
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    GenericRequest {
        call_type: RESPONSES.to_owned(),
        args: json_request(r#"{"model":"primary","input":"hello","stream":true}"#),
        logging: Some(handle.clone()),
        caller: Some(Arc::new(caller)),
    }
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
    let (calls, attempts) = inspecting_calls(&state, RESPONSES, Reply::Responses);
    let handle = logging(0.0);
    let outcome = calls
        .call_types
        .call_with(stream_request(key, &handle))
        .await
        .unwrap();
    let GenericOutcome::Stream(mut stream) = outcome else {
        panic!("expected a Responses stream");
    };
    assert_eq!(stream.next_chunk().await.unwrap().as_deref(), Some(PARTIAL));
    assert_reached_stamped(&attempts, &handle, &["primary-one"]);
    let next = stream.next_chunk().await;
    if allowed {
        assert_eq!(next.unwrap().as_deref(), Some(RESUMED));
        assert_reached_stamped(&attempts, &handle, &["primary-one", "backup-one"]);
    } else {
        let error = next.unwrap_err();
        assert!(class_message(&error.class()).contains("interrupted"));
        assert_reached_stamped(&attempts, &handle, &["primary-one"]);
    }
    stream.close().await;
}
