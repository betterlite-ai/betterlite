#![cfg(test)]

mod batch;
mod compaction;

use std::collections::BTreeMap;
use std::future::ready;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::messages_native_call::records::MessagesNativeCallResult;
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::GuardrailDetails;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router_ports::call_ports::MessagesDispatcher as _;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::executors::DuplicateCallType;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_completion::types::AttemptScope;
use betterlite_sdk::router_generic::ANTHROPIC_MESSAGES;
use betterlite_sdk::router_generic::ports::MessagesStreamSource as _;
use betterlite_sdk::router_passthrough::ALLM_PASSTHROUGH_ROUTE;
use betterlite_sdk::router_single_calls::AsyncCall;
use betterlite_semantic::{EmbedError, Embedder as _};
use futures_util::future::BoxFuture;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use serde_json::Number;

use super::attempt_executor::attempt_executors;
use super::embedder::{RouterEmbedder, router_embedder};
use super::error::RouterCallsError;
use super::ports::deployments_config;
use super::slot::chat_calls;
use super::stream_facts::StreamFacts;
use super::{CallExecutors, RouterCalls, assemble, completion_parts, router_calls};
use crate::app::inference::attempt_logging::tests::{Heard, recording};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::google_sdk_call::GoogleSdkCall;
use crate::failure_hook::hook::FailureHookInput;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::messages_call::{CallFailure, Context, MessagesCallError};
use crate::proxy_logging::failure_ports::tests::{SeenFailures, record_failures};
use crate::proxy_logging::ports::{DuringCall, HeadersCall, PreCall, ProxyHooks, SuccessCall};
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::RecordingProxyHooks;
use crate::routes::anthropic_messages::gateway::{GatewayRouterMessages, chat_failure};
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

const EMBED_CONFIG: &str = "model_list:\n  - model_name: embed\n    model_info:\n      id: embed-one\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\n  - model_name: embed-two\n    model_info:\n      id: embed-two\n    litellm_params:\n      model: openai/text-embedding-3-large\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 0\n";
const DEPLOYMENT_ONLY: &str = "model_list:\n  - model_name: embed\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\n";
const EMBEDDINGS: &str = r#"{"object":"list","model":"text-embedding-3-small","data":[{"object":"embedding","index":0,"embedding":[0.5,1.0]},{"object":"embedding","index":1,"embedding":[2.0,-1.5]}]}"#;
const PASSTHROUGH_ARGS: &str = r#"{"model":"primary","method":"POST","endpoint":"chat/completions","json":{"model":"primary","messages":[{"role":"user","content":"hi"}]}}"#;
const MESSAGES_ARGS: &str =
    r#"{"model":"primary","messages":[{"role":"user","content":"hi"}],"max_tokens":16}"#;
const MESSAGE_ANSWER: &str = r#"{"id":"msg_backup","type":"message","role":"assistant","model":"claude-3-5-haiku-20241022","content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}"#;
const MESSAGE_FAILURE: &str =
    r#"{"type":"error","error":{"type":"api_error","message":"upstream broke"}}"#;
const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];

fn environment() -> BTreeMap<String, String> {
    BTreeMap::from([
        (String::from("INITIAL_RETRY_DELAY"), String::from("0")),
        (String::from("MAX_RETRY_DELAY"), String::from("0")),
        (String::from("JITTER"), String::from("0")),
    ])
}

fn state_from(source: &str) -> Arc<ServerState> {
    let variables = environment();
    let config = ConfigLoader {
        lookup: variables.clone(),
    }
    .load(source)
    .unwrap();
    let executor = chat_executor(&config, &variables, StdRng::seed_from_u64(5)).unwrap();
    let memory = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        variables,
    )
    .unwrap();
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(memory),
    ))
}

fn installed(source: &str) -> Arc<ServerState> {
    let state = state_from(source);
    assert!(
        state
            .shared
            .router
            .install_from_config(&state.config, false, RouterConstruction::default())
            .unwrap()
    );
    state
}

// Two groups, the second the fallback of the first, each deployment at its own mock upstream.
fn fallback_config(models: [&str; 2], primary: SocketAddr, backup: SocketAddr) -> String {
    let [primary_model, backup_model] = models;
    format!(
        "model_list:\n  - model_name: primary\n    model_info:\n      id: primary-one\n    litellm_params:\n      model: {primary_model}\n      api_base: http://{primary}/v1\n      api_key: deployment-key\n  - model_name: backup\n    model_info:\n      id: backup-one\n    litellm_params:\n      model: {backup_model}\n      api_base: http://{backup}/v1\n      api_key: deployment-key\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 0\n  fallbacks: [{{primary: [backup]}}]\n"
    )
}

fn json_request(text: &str) -> RequestMap {
    serde_json::from_str(text).unwrap()
}

fn json_map(text: &str) -> JsonMap {
    serde_json::from_str(text).unwrap()
}

fn failing_upstream(body: &str) -> Serving {
    serve(reply("500 fixture", &JSON_HEADERS, body), Duration::ZERO).unwrap()
}

fn answering_upstream(body: &str) -> Serving {
    serve(reply("200 fixture", &JSON_HEADERS, body), Duration::ZERO).unwrap()
}

fn text_of<'map>(map: &'map JsonMap, key: &str) -> Option<&'map str> {
    map.get(key).and_then(JsonValue::as_str)
}

fn caller() -> UserAPIKeyAuth {
    let fields = BTreeMap::from([
        (
            String::from("user_id"),
            JsonData::String(String::from("owner")),
        ),
        (
            String::from("api_key"),
            JsonData::String(String::from("hashed-key")),
        ),
    ]);
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

// The aembedding call type no production executor serves yet: it records each call and answers two vectors.
struct FakeEmbeddings {
    failure: Option<ErrorClass>,
    seen: Mutex<Vec<RequestMap>>,
}

#[async_trait]
impl GenericCallExecutor for FakeEmbeddings {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        self.seen.lock().unwrap().push(request.args);
        if let Some(class) = &self.failure {
            return Err(GenericError::from(class.clone()));
        }
        Ok(GenericOutcome::Json(
            serde_json::from_str(EMBEDDINGS).unwrap(),
        ))
    }
}

#[derive(Clone)]
enum Script {
    Keep,
    Replace(JsonMap),
    Fail(ProxyHookError),
    Drop,
}

// Pre-call hooks that record what they saw and answer the script; the other hooks are the recording stand-in's.
struct ScriptedHooks {
    script: Script,
    seen: Mutex<Vec<(HookCallType, Option<JsonMap>)>>,
    inner: RecordingProxyHooks,
}

impl ProxyHooks for ScriptedHooks {
    fn pre_call_hook<'call>(
        &'call self,
        call: PreCall<'call>,
    ) -> BoxFuture<'call, Result<Option<JsonMap>, ProxyHookError>> {
        self.seen
            .lock()
            .unwrap()
            .push((call.call_type, call.data.clone()));
        let answer = match self.script.clone() {
            Script::Keep => Ok(call.data),
            Script::Replace(data) => Ok(Some(data)),
            Script::Fail(error) => Err(error),
            Script::Drop => Ok(None),
        };
        Box::pin(ready(answer))
    }

    fn during_call_hook<'call>(
        &'call self,
        call: DuringCall<'call>,
    ) -> BoxFuture<'call, Result<(), ProxyHookError>> {
        self.inner.during_call_hook(call)
    }

    fn post_call_success_hook<'call>(
        &'call self,
        call: SuccessCall<'call>,
    ) -> BoxFuture<'call, Result<JsonValue, ProxyHookError>> {
        self.inner.post_call_success_hook(call)
    }

    fn post_call_failure_hook<'call>(
        &'call self,
        input: FailureHookInput<'call>,
    ) -> BoxFuture<'call, Option<HttpException>> {
        self.inner.post_call_failure_hook(input)
    }

    fn post_call_response_headers_hook<'call>(
        &'call self,
        call: HeadersCall<'call>,
    ) -> BoxFuture<'call, BTreeMap<String, String>> {
        self.inner.post_call_response_headers_hook(call)
    }

    fn set_prompt_templates(&self, templates: Arc<dyn PromptTemplates>) {
        self.inner.set_prompt_templates(templates);
    }
}

// The assembled calls with the stand-in as the one aembedding executor, wrapped like every listed executor.
fn embedding_calls(state: &Arc<ServerState>, executor: &Arc<FakeEmbeddings>) -> RouterCalls {
    let shared_executor = Arc::clone(executor);
    let registered: Arc<dyn GenericCallExecutor> = shared_executor;
    assemble(
        state,
        completion_parts(state).unwrap(),
        vec![(String::from("aembedding"), registered)],
        Arc::new(GoogleSdkCall::new(state, &state.shared.environment).unwrap()),
    )
    .unwrap()
}

struct EmbedRun {
    answer: Result<Vec<Vec<f64>>, EmbedError>,
    hooks: Arc<ScriptedHooks>,
    executor: Arc<FakeEmbeddings>,
}

async fn embed_with(script: Script, failure: Option<ErrorClass>) -> EmbedRun {
    let state = installed(EMBED_CONFIG);
    let hooks = Arc::new(ScriptedHooks {
        script,
        seen: Mutex::new(Vec::new()),
        inner: RecordingProxyHooks::default(),
    });
    let shared_hooks = Arc::clone(&hooks);
    let installed_hooks: Arc<dyn ProxyHooks> = shared_hooks;
    install_hooks_service(&state.shared.proxy_logging, installed_hooks);
    let executor = Arc::new(FakeEmbeddings {
        failure,
        seen: Mutex::new(Vec::new()),
    });
    let calls = embedding_calls(&state, &executor);
    let embedder = RouterEmbedder {
        logging: Arc::clone(&state.shared.proxy_logging),
        calls,
    };
    let texts = [String::from("first"), String::from("second")];
    let answer = embedder.embedder("embed", caller()).embed(&texts).await;
    EmbedRun {
        answer,
        hooks,
        executor,
    }
}

fn bits(vectors: &[Vec<f64>]) -> Vec<Vec<u64>> {
    vectors
        .iter()
        .map(|vector| vector.iter().map(|value| value.to_bits()).collect())
        .collect()
}

fn input_texts(value: Option<&Json>) -> Vec<String> {
    let Some(Json::List(items)) = value else {
        panic!("the input is not a list");
    };
    items
        .iter()
        .map(|item| match item {
            Json::Text(text) => text.clone(),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
                panic!("an input item is not text")
            }
        })
        .collect()
}

fn object(value: Option<&Json>) -> &RequestMap {
    let Some(Json::Object(fields)) = value else {
        panic!("the value is not an object");
    };
    fields
}

fn embedding_failure(run: EmbedRun) -> EmbedError {
    let Err(error) = run.answer else {
        panic!("the embedding answered vectors");
    };
    error
}

#[tokio::test]
async fn router_calls_builds_from_the_startup_router() {
    let state = installed(EMBED_CONFIG);
    let calls: RouterCalls = router_calls(&state).unwrap();
    let held = state
        .shared
        .router_completion
        .get()
        .expect("the chat calls are kept");
    assert!(Arc::ptr_eq(&calls.completion.parts, &held.completion.parts));
    let shared = completion_parts(&state).unwrap().completion;
    assert!(Arc::ptr_eq(&calls.completion.counters, &shared.counters));
    assert!(Arc::ptr_eq(&calls.completion.settings, &shared.settings));
}

#[tokio::test]
async fn slot_two_router_calls_share_one_router_and_one_chat_calls() {
    let state = installed(EMBED_CONFIG);
    let first = router_calls(&state).unwrap();
    let second = router_calls(&state).unwrap();
    assert!(Arc::ptr_eq(&first.completion, &second.completion));
    assert!(Arc::ptr_eq(&first.generic, &second.generic));
    assert!(Arc::ptr_eq(&first.single, &second.single));
    let calls = chat_calls(&state).unwrap();
    assert!(Arc::ptr_eq(&calls, &chat_calls(&state).unwrap()));
}

#[rstest]
#[case::container("acreate_container")]
#[case::container_files("alist_container_files")]
#[case::video("avideo_generation")]
#[case::video_status("avideo_status")]
#[tokio::test]
async fn container_and_video_call_types_are_unknown(#[case] call_type: &str) {
    let state = installed(EMBED_CONFIG);
    let calls = router_calls(&state).unwrap();
    let answer = calls
        .generic
        .generic_call(GenericRequest {
            call_type: String::from(call_type),
            args: RequestMap::new(),
            logging: None,
            caller: None,
        })
        .await;
    let Err(GenericError::UnknownCallType(name)) = answer else {
        panic!("the {call_type} call found an executor");
    };
    assert_eq!(name, call_type);
}

#[rstest]
#[case::passthrough_twice(&[ALLM_PASSTHROUGH_ROUTE, ALLM_PASSTHROUGH_ROUTE], ALLM_PASSTHROUGH_ROUTE)]
#[case::messages_registered_by_the_router(&[ANTHROPIC_MESSAGES], ANTHROPIC_MESSAGES)]
#[tokio::test]
async fn duplicate_call_type_fails_the_assembly(#[case] names: &[&str], #[case] duplicate: &str) {
    let state = installed(EMBED_CONFIG);
    let executor: Arc<dyn GenericCallExecutor> = Arc::new(FakeEmbeddings {
        failure: None,
        seen: Mutex::new(Vec::new()),
    });
    let executors: CallExecutors = names
        .iter()
        .map(|name| (String::from(*name), Arc::clone(&executor)))
        .collect();
    let Err(RouterCallsError::Executors(DuplicateCallType(name))) = assemble(
        &state,
        completion_parts(&state).unwrap(),
        executors,
        Arc::new(GoogleSdkCall::new(&state, &state.shared.environment).unwrap()),
    ) else {
        panic!("the duplicate {duplicate} executor was registered");
    };
    assert_eq!(name, duplicate);
}

#[tokio::test]
async fn passthrough_call_falls_back_on_a_500() {
    let primary = failing_upstream(r#"{"error":"upstream broke"}"#);
    let backup = answering_upstream(r#"{"id":"relayed"}"#);
    let models = ["hosted_vllm/primary-model", "hosted_vllm/backup-model"];
    let state = installed(&fallback_config(models, primary.address, backup.address));
    let calls = router_calls(&state).unwrap();
    let outcome = calls
        .generic
        .generic_call(GenericRequest {
            call_type: String::from(ALLM_PASSTHROUGH_ROUTE),
            args: json_request(PASSTHROUGH_ARGS),
            logging: None,
            caller: None,
        })
        .await
        .unwrap();
    let GenericOutcome::Http(answer) = outcome else {
        panic!("the pass-through call answered no HTTP reply");
    };
    assert_eq!(answer.status, 200);
    let failed = primary.finish().unwrap();
    assert_eq!(failed.line, "POST /v1/chat/completions HTTP/1.1");
    let relayed = backup.finish().unwrap();
    assert_eq!(relayed.line, "POST /v1/chat/completions HTTP/1.1");
    assert!(relayed.body.contains("backup-model"), "{}", relayed.body);
}

#[tokio::test]
async fn anthropic_messages_call_falls_back_on_a_500() {
    let primary = failing_upstream(MESSAGE_FAILURE);
    let backup = answering_upstream(MESSAGE_ANSWER);
    let models = [
        "anthropic/claude-3-haiku-20240307",
        "anthropic/claude-3-5-haiku-20241022",
    ];
    let state = installed(&fallback_config(models, primary.address, backup.address));
    let calls = router_calls(&state).unwrap();
    let outcome = calls
        .generic
        .anthropic_messages(json_request(MESSAGES_ARGS))
        .await
        .unwrap();
    let GenericOutcome::Json(body) = outcome else {
        panic!("the messages call answered no JSON body");
    };
    let Json::Object(fields) = body else {
        panic!("the messages body is not an object");
    };
    assert_eq!(
        fields.get("id"),
        Some(&Json::Text(String::from("msg_backup")))
    );
    let failed = primary.finish().unwrap();
    assert!(failed.line.contains("/messages"), "{}", failed.line);
    assert!(
        failed.body.contains("claude-3-haiku-20240307"),
        "{}",
        failed.body
    );
    let answered = backup.finish().unwrap();
    assert!(answered.line.contains("/messages"), "{}", answered.line);
    assert!(
        answered.body.contains("claude-3-5-haiku-20241022"),
        "{}",
        answered.body
    );
}

#[tokio::test]
async fn embedder_runs_the_aembedding_hook_then_the_router() {
    let run = embed_with(Script::Keep, None).await;
    let vectors = run.answer.unwrap();
    assert_eq!(
        bits(&vectors),
        bits(&[vec![0.5_f64, 1.0_f64], vec![2.0_f64, -1.5_f64]])
    );
    let seen = run.hooks.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    let (call_type, data) = &seen[0];
    assert_eq!(*call_type, HookCallType::Known(CallType::Aembedding));
    let hooked = data.as_ref().expect("the hook sees the request");
    assert_eq!(text_of(hooked, "model"), Some("embed"));
    let input: Vec<&str> = hooked
        .get("input")
        .and_then(JsonValue::as_array)
        .expect("the hook sees the input list")
        .iter()
        .filter_map(JsonValue::as_str)
        .collect();
    assert_eq!(input, vec!["first", "second"]);
    let metadata = hooked
        .get("metadata")
        .and_then(JsonValue::as_object)
        .expect("the hook sees the spend metadata");
    assert_eq!(text_of(metadata, "user_api_key"), Some("hashed-key"));
    assert_eq!(text_of(metadata, "user_api_key_hash"), Some("hashed-key"));
    assert_eq!(text_of(metadata, "user_api_key_user_id"), Some("owner"));
}

#[tokio::test]
async fn embedder_sends_the_texts_and_spend_metadata_to_the_router() {
    let run = embed_with(Script::Keep, None).await;
    assert_eq!(run.answer.unwrap().len(), 2);
    let calls = run.executor.seen.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    let args = &calls[0];
    assert_eq!(input_texts(args.get("input")), vec!["first", "second"]);
    let metadata = object(args.get("metadata"));
    assert_eq!(
        metadata.get("user_api_key"),
        Some(&Json::Text(String::from("hashed-key")))
    );
    assert_eq!(
        metadata.get("user_api_key_user_id"),
        Some(&Json::Text(String::from("owner")))
    );
}

#[tokio::test]
async fn embedder_sends_what_the_hook_handed_back() {
    let rewritten = json_map(
        r#"{"model":"embed-two","input":["rewritten"],"metadata":{"tag":"hooked"},"ignored":true}"#,
    );
    let run = embed_with(Script::Replace(rewritten), None).await;
    assert_eq!(run.answer.unwrap().len(), 2);
    let calls = run.executor.seen.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    let args = &calls[0];
    assert_eq!(input_texts(args.get("input")), vec!["rewritten"]);
    let Some(Json::Text(model)) = args.get("model") else {
        panic!("the deployment model is not sent");
    };
    assert!(model.contains("text-embedding-3-large"), "{model}");
    let metadata = object(args.get("metadata"));
    assert_eq!(
        metadata.get("tag"),
        Some(&Json::Text(String::from("hooked")))
    );
    assert_eq!(metadata.get("user_api_key"), None);
    assert_eq!(args.get("ignored"), None);
}

// The assembled list over a stand-in aembedding executor, with a failure logger in the server's registry.
struct EmbeddingRig {
    calls: RouterCalls,
    executor: Arc<FakeEmbeddings>,
    failures: Arc<SeenFailures>,
}

fn embedding_rig(state: &Arc<ServerState>, failure: Option<ErrorClass>) -> EmbeddingRig {
    let failures = record_failures(state);
    let executor = Arc::new(FakeEmbeddings {
        failure,
        seen: Mutex::new(Vec::new()),
    });
    let calls = embedding_calls(state, &executor);
    EmbeddingRig {
        calls,
        executor,
        failures,
    }
}

impl EmbeddingRig {
    // one embedding call through the list on the scope the test hands it; true when it answered
    async fn attempt(&self, scope: &AttemptScope) -> bool {
        let input = AsyncCall::Embedding(Json::List(vec![Json::Text(String::from("hi"))]));
        self.calls
            .single
            .async_call("embed", input, RequestMap::new(), scope)
            .await
            .is_ok()
    }
}

#[rstest]
#[case::answered(None, 0)]
#[case::failed(Some(plain_error("upstream broke")), 1)]
#[tokio::test]
async fn attempt_executor_logging_stamps_the_pick_and_logs_a_failure_once(
    #[case] failure: Option<ErrorClass>,
    #[case] logged: usize,
) {
    let answers = failure.is_none();
    let server = installed(EMBED_CONFIG);
    let rig = embedding_rig(&server, failure);
    let handle = logging(0.0);
    let scope = AttemptScope {
        logging: Some(handle.clone()),
        caller: None,
    };
    assert_eq!(rig.attempt(&scope).await, answers);
    let seen = rig.executor.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(rig.failures.call_ids().len(), logged);
    let state = handle.state.lock().unwrap();
    assert_eq!(seen[0].get("model"), Some(&Json::Text(state.model.clone())));
    let written = &state.litellm_params;
    assert_eq!(written.get("model_info"), seen[0].get("model_info"));
    assert_eq!(written.get("metadata"), seen[0].get("metadata"));
    let info = object(written.get("model_info"));
    assert_eq!(info.get("id"), Some(&Json::Text(String::from("embed-one"))));
}

// one embedding attempt on the request's logging object, as the router's walk hands it to each executor
fn handed(handle: &LoggingHandle) -> GenericRequest {
    GenericRequest {
        call_type: String::from("aembedding"),
        args: json_request(
            r#"{"model":"openai/text-embedding-3-small","model_info":{"id":"embed-one"}}"#,
        ),
        logging: Some(handle.clone()),
        caller: None,
    }
}

#[tokio::test]
async fn attempt_executor_logging_a_retry_on_the_same_handle_logs_nothing_more() {
    let server = installed(EMBED_CONFIG);
    let (attempts, deployments) = recording(&server);
    let executor = Arc::new(FakeEmbeddings {
        failure: Some(plain_error("upstream broke")),
        seen: Mutex::new(Vec::new()),
    });
    let inner: Arc<dyn GenericCallExecutor> = Arc::<FakeEmbeddings>::clone(&executor);
    let listed = attempt_executors(
        Vec::new(),
        vec![(String::from("aembedding"), inner)],
        &attempts,
    );
    let handle = logging(0.0);
    let wrapped = &listed[0].1;
    wrapped
        .call(handed(&handle))
        .await
        .err()
        .expect("the first attempt fails");
    wrapped
        .call(handed(&handle))
        .await
        .err()
        .expect("the retry fails");
    assert_eq!(executor.seen.lock().unwrap().len(), 2);
    let logged = vec![Heard {
        id: Some(Json::Text(String::from("embed-one"))),
        headers: None,
    }];
    assert_eq!(deployments.heard(), logged);
}

#[tokio::test]
async fn attempt_executor_logging_without_a_handle_touches_no_state() {
    let handle = logging(0.0);
    let (model, params) = {
        let before = handle.state.lock().unwrap();
        (before.model.clone(), before.litellm_params.clone())
    };
    let server = installed(EMBED_CONFIG);
    let rig = embedding_rig(&server, None);
    assert!(rig.attempt(&AttemptScope::default()).await);
    assert_eq!(rig.executor.seen.lock().unwrap().len(), 1);
    assert!(rig.failures.call_ids().is_empty());
    let after = handle.state.lock().unwrap();
    assert_eq!(after.model, model);
    assert_eq!(after.litellm_params, params);
}

fn proxy_error(code: &str, message: &str) -> ProxyHookError {
    ProxyHookError::Proxy(Box::new(ProxyException {
        message: String::from(message),
        error_type: String::from("rate_limit_error"),
        param: None,
        code: String::from(code),
        openai_code: None,
        headers: BTreeMap::new(),
        provider_specific_fields: BTreeMap::new(),
    }))
}

#[rstest]
#[case::rate_limited(ProxyHookError::Http { status: 429, detail: String::from("slow down") }, 429, "slow down")]
#[case::budget(ProxyHookError::Http { status: 400, detail: String::from("over budget") }, 400, "over budget")]
#[case::guardrail(ProxyHookError::GuardrailRaised { message: String::from("blocked"), guardrail_name: None, status: 400, blocked_content: true }, 400, "blocked")]
#[case::rate_limit_exception(proxy_error("429", "rate limited"), 429, "rate limited")]
#[case::unavailable_exception(proxy_error("503", "limiter down"), 503, "limiter down")]
#[tokio::test]
async fn hook_error_with_a_status_is_an_embed_http_error(
    #[case] failure: ProxyHookError,
    #[case] status: u16,
    #[case] message: &str,
) {
    let run = embed_with(Script::Fail(failure), None).await;
    assert!(run.executor.seen.lock().unwrap().is_empty());
    let EmbedError::Http {
        status_code,
        detail,
    } = embedding_failure(run)
    else {
        panic!("the hook's HTTP error lost its status");
    };
    assert_eq!(status_code, status);
    assert_eq!(detail, message);
}

#[rstest]
#[case::other(ProxyHookError::Other(String::from("hook broke")), "hook broke")]
#[case::codeless_exception(proxy_error("rate_limit", "no status"), "no status")]
#[case::rejected(ProxyHookError::RejectedRequest { message: String::from("rejected"), model: String::from("embed") }, "rejected")]
#[tokio::test]
async fn hook_error_without_a_status_is_an_embedding_failure(
    #[case] failure: ProxyHookError,
    #[case] message: &str,
) {
    let run = embed_with(Script::Fail(failure), None).await;
    assert!(run.executor.seen.lock().unwrap().is_empty());
    let EmbedError::Other(text) = embedding_failure(run) else {
        panic!("a hook error without a status became an HTTP error");
    };
    assert_eq!(text, message);
}

#[rstest]
#[case::dropped(Script::Drop, "no request")]
#[case::reshaped(
    Script::Replace(json_map(r#"{"model":"embed","metadata":{}}"#)),
    "input"
)]
#[tokio::test]
async fn hook_answer_that_is_no_embedding_request_fails(
    #[case] script: Script,
    #[case] named: &str,
) {
    let run = embed_with(script, None).await;
    assert!(run.executor.seen.lock().unwrap().is_empty());
    let EmbedError::Other(text) = embedding_failure(run) else {
        panic!("the reshaped request became an HTTP error");
    };
    assert!(text.contains(named), "{text}");
}

#[tokio::test]
async fn router_status_is_an_embedding_failure() {
    let class = ErrorClass::GuardrailRaised(Box::new(GuardrailDetails {
        guardrail_name: None,
        message: String::from("blocked by policy"),
        status_code: 403,
        blocked_content: true,
    }));
    let run = embed_with(Script::Keep, Some(class)).await;
    assert_eq!(run.executor.seen.lock().unwrap().len(), 1);
    let EmbedError::Other(detail) = embedding_failure(run) else {
        panic!("the router exception became an HTTP error");
    };
    assert_eq!(detail, "blocked by policy");
}

#[tokio::test]
async fn plain_router_error_has_no_http_status() {
    let run = embed_with(Script::Keep, Some(plain_error("embedding failed"))).await;
    let EmbedError::Other(detail) = embedding_failure(run) else {
        panic!("a plain exception became an HTTP error");
    };
    assert_eq!(detail, "embedding failed");
}

#[tokio::test]
async fn router_error_is_an_embedding_failure() {
    let state = installed(EMBED_CONFIG);
    let embedder = router_embedder(&state).unwrap();
    let texts = [String::from("first")];
    let Err(EmbedError::Other(text)) = embedder.embedder("embed", caller()).embed(&texts).await
    else {
        panic!("the router embedded without an aembedding executor");
    };
    assert!(text.contains("aembedding"), "{text}");
}

#[rstest]
#[case::defaults("", [Some(6000.0_f64), None, None, None, None, Some(600.0_f64)])]
#[case::router_timeout("router_settings:\n  timeout: 30\n  stream_timeout: 20\n", [Some(30.0_f64), Some(30.0_f64), None, None, Some(20.0_f64), Some(600.0_f64)])]
#[case::request_timeout("litellm_settings:\n  request_timeout: 45\n", [Some(45.0_f64), None, None, Some(45.0_f64), None, Some(600.0_f64)])]
#[case::both("router_settings:\n  timeout: 30\nlitellm_settings:\n  request_timeout: 6000\n", [Some(30.0_f64), Some(30.0_f64), Some(6000.0_f64), Some(6000.0_f64), None, Some(600.0_f64)])]
#[case::pass_through("general_settings:\n  pass_through_request_timeout: 45.5\n", [Some(6000.0_f64), None, None, None, None, Some(45.5_f64)])]
fn deployments_config_follows_router_init(#[case] extra: &str, #[case] expected: [Option<f64>; 6]) {
    let state = state_from(&format!("{DEPLOYMENT_ONLY}{extra}"));
    let config = deployments_config(&state);
    let read: Vec<Option<u64>> = [
        config.timeout,
        config.explicit_timeout,
        config.request_timeout,
        config.configured_request_timeout,
        config.stream_timeout,
        config.pass_through_timeout,
    ]
    .iter()
    .map(|value| value.map(f64::to_bits))
    .collect();
    let wanted: Vec<Option<u64>> = expected
        .iter()
        .map(|value| value.map(f64::to_bits))
        .collect();
    assert_eq!(read, wanted);
    assert!(config.default_litellm_params.is_empty());
}

#[test]
fn stream_facts_report_the_dispatched_model_and_nothing_buffered() {
    let facts = StreamFacts {
        model: String::from("claude-3-haiku-20240307"),
    };
    assert_eq!(facts.model().as_deref(), Some("claude-3-haiku-20240307"));
    assert!(!facts.has_buffered_provider_output());
    assert!(facts.chunks().is_none());
    assert!(facts.messages().is_none());
    assert!(facts.hidden_params().is_empty());
}

fn call_failure(status: Option<u16>, error_type: Option<&str>) -> MessagesCallError {
    MessagesCallError::Call(Box::new(CallFailure {
        status,
        message: String::from("bridge failed"),
        error_type: error_type.map(str::to_owned),
        param: Some(String::from("temperature")),
        headers: BTreeMap::new(),
        timeout: None,
        cooldown: None,
        provider_headers: None,
    }))
}

fn context_failure(status: u16) -> MessagesCallError {
    MessagesCallError::Context(Context {
        status,
        message: String::from("bridge failed"),
    })
}

#[rstest]
#[case::client_side(context_failure(499), "BadRequestError", Some(499))]
#[case::server_side(context_failure(500), "InternalServerError", Some(500))]
#[case::authentication(context_failure(401), "AuthenticationError", Some(401))]
#[case::permission(context_failure(403), "PermissionDeniedError", Some(403))]
#[case::not_found(context_failure(404), "NotFoundError", Some(404))]
#[case::timeout(context_failure(408), "Timeout", Some(408))]
#[case::gateway_timeout(context_failure(504), "Timeout", Some(504))]
#[case::rate_limit(context_failure(429), "RateLimitError", Some(429))]
#[case::bad_gateway(context_failure(502), "BadGatewayError", Some(502))]
#[case::unavailable(context_failure(503), "ServiceUnavailableError", Some(503))]
#[case::unlisted_server_status(context_failure(501), "APIError", Some(501))]
#[case::wire_not_implemented(
    call_failure(Some(501), Some("internal_server_error")),
    "APIError",
    Some(501)
)]
#[case::wire_invalid_request(
    call_failure(Some(400), Some("invalid_request_error")),
    "BadRequestError",
    Some(400)
)]
#[case::wire_authentication(
    call_failure(Some(401), Some("authentication_error")),
    "AuthenticationError",
    Some(401)
)]
#[case::class_name_kept(
    call_failure(Some(400), Some("ContextWindowExceededError")),
    "ContextWindowExceededError",
    Some(400)
)]
#[case::untyped_call(call_failure(None, None), "InternalServerError", None)]
fn chat_bridge_failure_keeps_its_class_and_status(
    #[case] error: MessagesCallError,
    #[case] class: &str,
    #[case] status: Option<u16>,
) {
    let failure = chat_failure(error);
    assert_eq!(failure.class, class);
    assert_eq!(failure.status, status);
    assert_eq!(failure.message, "bridge failed");
    assert_eq!(failure.model, None);
    assert_eq!(failure.provider, None);
}

#[tokio::test]
async fn router_messages_read_the_proxy_call_settings() {
    let upstream = answering_upstream(
        r#"{"id":"chatcmpl-1","object":"chat.completion","created":1730000000,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"bridged"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":3,"total_tokens":8}}"#,
    );
    let source = format!(
        "litellm_settings:\n  use_chat_completions_url_for_anthropic_messages: true\nmodel_list:\n  - model_name: primary\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://{}/v1\n      api_key: deployment-key\n",
        upstream.address
    );
    let state = installed(&source);
    let dispatcher = GatewayRouterMessages::new(&state).unwrap();
    let input = serde_json::from_str(
        r#"{"request":{"model":"openai/gpt-4o-mini","max_tokens":77,"messages":[{"role":"user","content":"hi"}]}}"#,
    ).unwrap();
    let outcome = dispatcher.dispatch(input).await.unwrap();
    let MessagesNativeCallResult::Chat(call) = outcome.result else {
        panic!("the proxy setting did not select the chat bridge");
    };
    let answer = dispatcher.chat(*call).await.unwrap();
    let MessagesEntryResult::Response(body) = answer.answer else {
        panic!("the bridge did not return a message");
    };
    assert!(serde_json::to_string(&body).unwrap().contains("bridged"));
    let sent = upstream.finish().unwrap();
    assert!(sent.line.contains("/chat/completions"));
    assert_eq!(
        json_request(&sent.body).get("max_tokens"),
        Some(&Json::Number(Number::from(77_u32)))
    );
    assert!(
        dispatcher
            .redactor()
            .redact_string("Bearer abcdefghijklmnop")
            .contains("REDACTED")
    );
}
