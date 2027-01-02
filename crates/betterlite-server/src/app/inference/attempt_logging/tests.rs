#![cfg(test)]

use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_error::error::{ErrorClass, ErrorContext, class_message};
use betterlite_logging::logging_failure::deployment::{
    DeploymentFailureEvent, DeploymentFailureListener,
};
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_logging::logging_pre_post::masking::mask_api_base;
use betterlite_logging::logging_state::events::is_sync_litellm_request;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use chrono::Utc;
use indexmap::IndexMap;
use rstest::rstest;

use super::{AttemptLogging, exception_facts, record_attempt, stamp_state};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::router_completion::chat_target::tests::delivery;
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
    let started = attempts
        .stamp(&handle, &request, Some("aembedding"))
        .unwrap();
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

fn request(json: &str) -> RequestMap {
    serde_json::from_str(json).unwrap()
}

// a call's own state, which no handle wraps yet, gets what the locked stamp writes on the request's object
#[rstest]
#[case::embedding("aembedding")]
#[case::image_generation("aimage_generation")]
#[case::moderation("amoderation")]
#[case::rerank("arerank")]
#[case::speech("aspeech")]
#[case::transcription("atranscription")]
fn stamp_state_writes_the_fields_the_locked_stamp_writes(#[case] call_type: &str) {
    let (attempts, _) = recording(&state_for(&empty_config()));
    let request = attempt();
    let locked = logging(0.0);
    attempts.stamp(&locked, &request, Some(call_type)).unwrap();
    let bare = Arc::try_unwrap(logging(0.0).state).ok().unwrap();
    let mut state = bare.into_inner().unwrap();
    stamp_state(&mut state, &request, Some(call_type)).unwrap();
    let stamped = locked.state.lock().unwrap();
    assert_eq!(state.model, stamped.model);
    assert_eq!(state.litellm_params, stamped.litellm_params);
    let written = &state.litellm_params;
    assert_eq!(written.get("model_info"), request.get("model_info"));
    let Some(Json::Object(metadata)) = written.get("metadata") else {
        panic!("the attempt's metadata is not written");
    };
    assert_eq!(metadata.get("model_group"), Some(&text("embed")));
    let deployment = text("openai/text-embedding-3-small");
    assert_eq!(metadata.get("deployment"), Some(&deployment));
}

#[rstest]
#[case::model_no_text(r#"{"model":1}"#, "aspeech")]
#[case::unknown_call_type(ATTEMPT, "anot_a_call")]
fn stamp_state_refuses_what_the_locked_stamp_refuses(#[case] json: &str, #[case] call_type: &str) {
    let handle = logging(0.0);
    let mut state = handle.state.lock().unwrap();
    let Err(_refused) = stamp_state(&mut state, &request(json), Some(call_type)) else {
        panic!("{call_type} stamped {json}");
    };
    assert_eq!(state.model, "gpt-4o");
}

// a direct vector store call: no model, so update_environment_variables keeps the object's own
#[rstest]
#[case::absent(None)]
#[case::null(Some(Json::Null))]
fn stamp_without_a_model_keeps_the_model_and_writes_the_metadata(#[case] model: Option<Json>) {
    let (attempts, _) = recording(&state_for(&empty_config()));
    let handle = logging(0.0);
    let mut direct = request(
        r#"{"vector_store_id":"vs-1","custom_llm_provider":"openai","metadata":{"user_api_key_alias":"team-a"}}"#,
    );
    if let Some(value) = model {
        direct.insert("model".to_owned(), value);
    }
    attempts
        .stamp(&handle, &direct, Some("avector_store_search"))
        .unwrap();
    let state = handle.state.lock().unwrap();
    assert_eq!(state.model, "gpt-4o");
    assert_eq!(state.litellm_params.get("metadata"), direct.get("metadata"));
    assert_eq!(state.custom_llm_provider.as_deref(), Some("openai"));
}

#[rstest]
#[case::generic_stamp(true)]
#[case::fine_tuning_record(false)]
fn a_model_that_is_no_text_fails(#[case] generic: bool) {
    let (attempts, _) = recording(&state_for(&empty_config()));
    let handle = logging(0.0);
    let mut request = attempt();
    request.insert("model".to_owned(), Json::Bool(true));
    let error = if generic {
        attempts
            .stamp(&handle, &request, Some("aembedding"))
            .unwrap_err()
    } else {
        record_attempt(&handle, &request).unwrap_err()
    };
    assert_eq!(
        class_message(&error.class),
        "the model value must be a string"
    );
    assert_eq!(handle.state.lock().unwrap().model, "gpt-4o");
}

#[test]
fn record_attempt_still_needs_a_model() {
    let handle = logging(0.0);
    let mut request = attempt();
    request.shift_remove("model");
    let error = record_attempt(&handle, &request).unwrap_err();
    assert_eq!(
        class_message(&error.class),
        "the model value must be a string"
    );
}

// router.py's no-deployment path still logs the merged api_base, so its query-string key is masked there too
#[rstest]
#[case::generic(Some("aembedding"))]
#[case::chat(None)]
fn stamp_masks_a_query_key_without_a_picked_deployment(#[case] call_type: Option<&str>) {
    let (attempts, _) = recording(&state_for(&empty_config()));
    let handle = logging(0.0);
    let keyed = request(
        r#"{"model":"openai/text-embedding-3-small","api_base":"http://127.0.0.1:1/v1?key=hidden1234","metadata":{"api_base":"http://127.0.0.1:1/v1?key=hidden5678"},"litellm_metadata":{"api_base":"http://127.0.0.1:1/v1?key=hidden9012"}}"#,
    );
    attempts.stamp(&handle, &keyed, call_type).unwrap();
    let state = handle.state.lock().unwrap();
    let params = &state.litellm_params;
    let masked = text("http://127.0.0.1:1/v1?key=*****");
    assert_eq!(params.get("api_base"), Some(&masked));
    let Some(Json::Object(metadata)) = params.get("metadata") else {
        panic!("missing metadata");
    };
    let Some(Json::Object(routed)) = params.get("litellm_metadata") else {
        panic!("missing litellm_metadata");
    };
    assert_eq!(metadata.get("api_base"), Some(&masked));
    assert_eq!(routed.get("api_base"), Some(&masked));
    assert!(
        !serde_json::to_string(params)
            .unwrap()
            .contains("key=hidden")
    );
}

#[rstest]
#[case::embedding("aembedding", Some("aembedding"))]
#[case::text_completion("atext_completion", Some("acompletion"))]
#[case::chat("acompletion", Some("acompletion"))]
#[case::responses("aresponses", Some("aresponses"))]
#[case::transcription("atranscription", None)]
#[case::generate_content("agenerate_content", Some("agenerate_content"))]
#[case::generate_stream("agenerate_content_stream", Some("agenerate_content_stream"))]
#[case::passthrough("allm_passthrough_route", Some("allm_passthrough_route"))]
#[case::realtime("_arealtime", Some("_arealtime"))]
#[case::websocket("_aresponses_websocket", None)]
#[case::blocking_embedding("embedding", None)]
#[case::image_generation("aimage_generation", None)]
#[case::rerank("arerank", None)]
#[case::file_delete("afile_delete", None)]
#[case::translated_completion("aadapter_completion", Some("acompletion"))]
fn stamp_marks_the_async_call_types(#[case] call_type: &str, #[case] flag: Option<&str>) {
    let (attempts, _) = recording(&state_for(&empty_config()));
    let handle = logging(0.0);
    let sent = attempt();
    attempts.stamp(&handle, &sent, Some(call_type)).unwrap();
    let state = handle.state.lock().unwrap();
    let params = &state.litellm_params;
    if let Some(key) = flag {
        assert_eq!(params.get(key), Some(&Json::Bool(true)));
    }
    assert_eq!(is_sync_litellm_request(params), flag.is_none());
    assert_eq!(sent, attempt());
}

#[test]
fn async_text_completion_sets_its_own_marker() {
    let (attempts, _) = recording(&state_for(&empty_config()));
    let handle = logging(0.0);
    let mut sent = attempt();
    sent.insert("acompletion".to_owned(), Json::Bool(false));
    attempts
        .stamp(&handle, &sent, Some("atext_completion"))
        .unwrap();
    let state = handle.state.lock().unwrap();
    assert_eq!(
        state.litellm_params.get("acompletion"),
        Some(&Json::Bool(true))
    );
}

#[test]
fn an_unknown_call_type_is_rejected_before_stamping() {
    let (attempts, _) = recording(&state_for(&empty_config()));
    let handle = logging(0.0);
    let failure = attempts
        .stamp(&handle, &attempt(), Some("unknown_call"))
        .unwrap_err();
    assert!(class_message(&failure.class).contains("unknown_call"));
    assert_eq!(handle.state.lock().unwrap().model, "gpt-4o");
}

#[rstest]
#[case::named(Some("openai"), Some("openai"))]
#[case::empty(Some(""), None)]
#[case::absent(None, None)]
fn stamp_records_the_attempts_provider(
    #[case] given: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let (attempts, _) = recording(&state_for(&empty_config()));
    let handle = logging(0.0);
    handle.state.lock().unwrap().custom_llm_provider = Some("azure".to_owned());
    let mut sent = attempt();
    if let Some(provider) = given {
        sent.insert("custom_llm_provider".to_owned(), text(provider));
    }
    attempts.stamp(&handle, &sent, Some("aembedding")).unwrap();
    let state = handle.state.lock().unwrap();
    assert_eq!(state.custom_llm_provider.as_deref(), expected);
}

#[test]
fn passthrough_clears_the_previous_attempts_provider_and_deployment() {
    let (attempts, _) = recording(&state_for(&empty_config()));
    let handle = logging(0.0);
    let mut first = attempt();
    let provider = "custom_llm_provider";
    first.insert(provider.to_owned(), text("azure"));
    let metadata = request(r#"{"model_info":{"id":"embed-one"}}"#);
    first.insert("litellm_metadata".to_owned(), Json::Object(metadata));
    let call = Some("allm_passthrough_route");
    attempts.stamp(&handle, &first, call).unwrap();
    {
        let state = handle.state.lock().unwrap();
        assert_eq!(state.custom_llm_provider.as_deref(), Some("azure"));
        assert_eq!(state.litellm_params.get(provider), Some(&text("azure")));
        assert_eq!(state.model_call_details.get(provider), Some(&text("azure")));
    }
    let direct = request(r#"{"model":"unrouted"}"#);
    attempts.stamp(&handle, &direct, call).unwrap();
    let state = handle.state.lock().unwrap();
    assert_eq!(state.custom_llm_provider, None);
    assert_eq!(state.litellm_params.get(provider), Some(&Json::Null));
    assert_eq!(state.model_call_details.get(provider), Some(&Json::Null));
    assert_eq!(state.litellm_params.get("model_info"), Some(&Json::Null));
    assert_eq!(state.litellm_params.get("metadata"), Some(&Json::Null));
    assert_eq!(
        state.litellm_params.get("litellm_metadata"),
        Some(&Json::Null)
    );
}

#[test]
fn passthrough_keeps_no_log_and_limits_the_logged_proxy_fields() {
    let (attempts, _) = recording(&state_for(&empty_config()));
    let handle = logging(0.0);
    let direct = request(
        r#"{"model":"unrouted","no-log":true,"proxy_server_request":{
        "body":{"user":"viewer","input":"private"},
        "headers":{"user-agent":"widget","authorization":"private"}}}"#,
    );
    attempts
        .stamp(&handle, &direct, Some("allm_passthrough_route"))
        .unwrap();
    let state = handle.state.lock().unwrap();
    let params = &state.litellm_params;
    assert_eq!(params.get("no-log"), Some(&Json::Bool(true)));
    let safe = request(r#"{"body":{"user":"viewer"},"headers":{"user-agent":"widget"}}"#);
    assert_eq!(
        params.get("proxy_server_request"),
        Some(&Json::Object(safe))
    );
}

#[rstest]
#[case::underscore(r#"{"no_log":true}"#, true)]
#[case::hyphen(r#"{"no-log":true}"#, true)]
#[case::named_true(r#"{"no_log":true,"no-log":false}"#, true)]
#[case::named_false(r#"{"no_log":false,"no-log":true}"#, true)]
#[case::named_null(r#"{"no_log":null,"no-log":true}"#, true)]
#[case::both_false(r#"{"no_log":false,"no-log":false}"#, false)]
#[case::absent("{}", false)]
#[tokio::test]
async fn passthrough_failure_respects_both_no_log_spellings(
    #[case] flags: &str,
    #[case] private: bool,
) {
    let server = state_for(&empty_config());
    let external = delivery(&server);
    let (attempts, internal) = recording(&server);
    let handle = logging(0.0);
    let mut direct = request(flags);
    direct.insert("model".to_owned(), text("unrouted"));
    let started = attempts
        .stamp(&handle, &direct, Some("allm_passthrough_route"))
        .unwrap();
    let failure = plain_error("passthrough failed");
    attempts.failed(&handle, &failure, None, started).await;

    let heard = internal.heard();
    assert_eq!(heard.len(), 1);
    assert!(heard[0].id.is_none());
    assert!(external.sync.lock().unwrap().is_empty());
    assert_eq!(
        external.asynchronous.lock().unwrap().len(),
        usize::from(!private)
    );
    let state = handle.state.lock().unwrap();
    assert_eq!(
        state.litellm_params.get("no-log"),
        Some(&Json::Bool(private))
    );
}

#[rstest]
#[case::generic_override(Some("aembedding"), Some(false), Some(false), Some("u-1"))]
#[case::generic_absent(Some("aembedding"), None, Some(true), Some("u-1"))]
#[case::chat_keeps_its_own(None, Some(false), Some(true), Some(""))]
fn stamp_syncs_the_stream_flag_and_user(
    #[case] call_type: Option<&str>,
    #[case] stream: Option<bool>,
    #[case] expected: Option<bool>,
    #[case] user: Option<&str>,
) {
    let (attempts, _) = recording(&state_for(&empty_config()));
    let handle = logging(0.0);
    handle.state.lock().unwrap().stream = Some(true);
    let mut sent = attempt();
    sent.insert("user".to_owned(), text("u-1"));
    if let Some(flag) = stream {
        sent.insert("stream".to_owned(), Json::Bool(flag));
    }
    attempts.stamp(&handle, &sent, call_type).unwrap();
    let state = handle.state.lock().unwrap();
    assert_eq!(state.stream, expected);
    assert_eq!(state.user.as_deref(), user);
}

// responses/main.py hands the logger the router's litellm_metadata, so the failure counters read the picked deployment
#[rstest]
#[case::responses("aresponses", "litellm_metadata")]
#[case::blocking_responses("responses", "litellm_metadata")]
#[case::embedding("aembedding", "metadata")]
fn responses_log_the_routers_metadata(#[case] call_type: &str, #[case] bucket: &str) {
    let (attempts, _) = recording(&state_for(&empty_config()));
    let handle = logging(0.0);
    let sent = request(
        r#"{"model":"openai/gpt-4o","model_info":{"id":"resp-one"},"metadata":{"project":"example","model_group":"caller"},"litellm_metadata":{"model_group":"routed","deployment":"openai/gpt-4o"}}"#,
    );
    attempts.stamp(&handle, &sent, Some(call_type)).unwrap();
    let state = handle.state.lock().unwrap();
    assert_eq!(state.litellm_params.get("metadata"), sent.get(bucket));
    let routed = state.litellm_params.get("litellm_metadata");
    assert_eq!(routed, sent.get("litellm_metadata"));
}

#[rstest]
#[case::create("avector_store_create")]
#[case::update("avector_store_update")]
#[case::responses("aresponses")]
fn provider_metadata_alone_never_supplies_the_logged_key_alias(#[case] call_type: &str) {
    let (attempts, _) = recording(&state_for(&empty_config()));
    let handle = logging(0.0);
    let sent = request(r#"{"metadata":{"user_api_key_alias":"provider"}}"#);
    attempts.stamp(&handle, &sent, Some(call_type)).unwrap();
    let state = handle.state.lock().unwrap();
    assert!(!state.litellm_params.contains_key("metadata"));
}

#[rstest]
#[case::create("avector_store_create")]
#[case::update("avector_store_update")]
#[case::responses("aresponses")]
fn an_explicit_empty_router_bucket_replaces_the_authenticated_metadata(#[case] call_type: &str) {
    let (attempts, _) = recording(&state_for(&empty_config()));
    let handle = logging(0.0);
    let auth = request(r#"{"metadata":{"user_api_key_alias":"authenticated"}}"#);
    handle.state.lock().unwrap().litellm_params.extend(auth);
    let sent = request(r#"{"metadata":{"user_api_key_alias":"provider"},"litellm_metadata":{}}"#);
    attempts.stamp(&handle, &sent, Some(call_type)).unwrap();
    let state = handle.state.lock().unwrap();
    assert_eq!(
        state.litellm_params.get("metadata"),
        sent.get("litellm_metadata")
    );
}

#[test]
fn responses_without_router_metadata_keep_the_request_alias() {
    let (attempts, _) = recording(&state_for(&empty_config()));
    let handle = logging(0.0);
    let auth = request(r#"{"metadata":{"user_api_key_alias":"authenticated"}}"#);
    handle
        .state
        .lock()
        .unwrap()
        .litellm_params
        .extend(auth.clone());
    let sent = request(r#"{"model":"openai/gpt-4o","metadata":{"user_api_key_alias":"provider"}}"#);
    attempts.stamp(&handle, &sent, Some("aresponses")).unwrap();
    let state = handle.state.lock().unwrap();
    assert_eq!(state.litellm_params.get("metadata"), auth.get("metadata"));
}

#[tokio::test]
async fn failed_logs_once_with_the_stamped_model_info_and_the_provider_headers() {
    let (attempts, seen) = recording(&state_for(&empty_config()));
    let handle = logging(0.0);
    let started = attempts.stamp(&handle, &attempt(), None).unwrap();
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
    let started = attempts.stamp(&handle, &attempt(), None).unwrap();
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
