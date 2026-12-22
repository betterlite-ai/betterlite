#![cfg(test)]

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::SystemTime;

use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_base::inputs::GuardrailLogTarget;
use betterlite_guardrails::guardrail_startup::from_config::start_from_config;
use betterlite_guardrails::unified_dispatch::registry::ResponseKind;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_guardrails::guardrails::pipeline_executor::step::unified::logging_call_type;
use betterlite_server_guardrails::guardrails::unified_guardrail::hooks::{
    CallResponse, GuardrailToRun, HookRequest, InputCall,
};
use betterlite_server_guardrails::guardrails::unified_stream::round::request_log_target;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;

use super::clock::SystemClock;
use super::hooks::{ProductionUnifiedHooks, UnifiedHooksError, unified_hooks};
use super::kind::response_kind;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{PreCallReturn, ProxyCallback};
use crate::guardrails::hook_execution::execute::{
    CallContext, GuardrailHook, HookAnswer, UnifiedCall, UnifiedHooks as _,
};
use crate::guardrails::pipeline_executor::hooks::{
    PipelineGuardrail as _, PipelineUnifiedHooks, StepGuardrail,
};
use crate::guardrails::unified_guardrail::apply_record::InvocationClock as _;
use crate::guardrails::unified_guardrail::hooks::GuardrailSkipDefaults;
use crate::proxy_logging::state::callbacks::callbacks;
use crate::proxy_logging::translations::registry::{
    install_translations, translation_registry, translations,
};
use crate::python_hooks::PythonHooks;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared_from_process;
use crate::state::ServerState;

const CONFIG: &str = "\
guardrails:
  - guardrail_name: filter
    litellm_params: {guardrail: litellm_content_filter, mode: [pre_call, during_call, post_call], blocked_words: [{keyword: forbidden, action: BLOCK}]}
model_list:
  - {model_name: g, litellm_params: {model: openai/up, api_base: 'http://127.0.0.1:9/v1', api_key: deployment-key}}
";

const CLEAN_REQUEST: &str =
    r#"{"model":"g","messages":[{"role":"user","content":"allowed"}],"guardrails":["filter"]}"#;
const FORBIDDEN_REQUEST: &str = r#"{"model":"g","messages":[{"role":"user","content":"this is forbidden"}],"guardrails":["filter"]}"#;
const UNGUARDED_REQUEST: &str = r#"{"model":"g","messages":[{"role":"user","content":"allowed"}]}"#;
const UNGUARDED_FORBIDDEN_REQUEST: &str =
    r#"{"model":"g","messages":[{"role":"user","content":"forbidden"}]}"#;

const CLEAN_RESPONSE: &str = r#"{"id":"chatcmpl-1","object":"chat.completion","created":7,"model":"g","choices":[{"index":0,"message":{"role":"assistant","content":"allowed"},"finish_reason":"stop"}]}"#;
const FORBIDDEN_RESPONSE: &str = r#"{"id":"chatcmpl-1","object":"chat.completion","created":7,"model":"g","choices":[{"index":0,"message":{"role":"assistant","content":"forbidden"},"finish_reason":"stop"}]}"#;

struct ProviderlessSelfRecord {
    records: usize,
    fails: bool,
}

impl GuardrailContract for ProviderlessSelfRecord {
    fn apply_guardrail(
        &self,
        inputs: GuardrailApiInputs,
        request_data: &mut BTreeMap<String, GuardrailValue>,
        _input_type: GuardrailInputType,
        _logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> impl Future<Output = Result<GuardrailApiInputs, GuardrailFailure>> + Send {
        let bucket_key = if request_data.contains_key("litellm_metadata") {
            "litellm_metadata"
        } else {
            "metadata"
        };
        let bucket = request_data
            .entry(bucket_key.to_owned())
            .or_insert_with(|| GuardrailValue::Object(BTreeMap::new()));
        if let GuardrailValue::Object(metadata) = bucket {
            let records = metadata
                .entry("standard_logging_guardrail_information".to_owned())
                .or_insert_with(|| GuardrailValue::Array(Vec::new()));
            if let GuardrailValue::Array(entries) = records {
                for _ in 0..self.records {
                    entries.push(guard_value(
                        r#"{"guardrail_name":"filter","guardrail_status":"guardrail_intervened"}"#,
                    ));
                }
            }
        }
        let outcome = if self.fails {
            Err(GuardrailFailure::Http {
                status: 400,
                detail: "blocked".to_owned(),
            })
        } else {
            Ok(inputs)
        };
        std::future::ready(outcome)
    }
}

fn config_with_extra(extra: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&format!("{CONFIG}{extra}"))
    .expect("the config parses")
}

fn base_config() -> Config {
    config_with_extra("")
}

fn bare_state_with(config: &Config) -> Arc<ServerState> {
    let chat = chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(1))
        .expect("the chat executor builds");
    let shared = shared_from_process(config, &chat, Arc::new(PythonHooks::new(None)))
        .expect("the shared state builds");
    Arc::new(ServerState::new(config, Arc::new(chat), shared))
}

async fn loaded_state_with(config: &Config) -> Arc<ServerState> {
    let state = bare_state_with(config);
    start_from_config(
        &state.shared.guardrails.runtime,
        &config.sections.guardrail_params,
    )
    .await
    .expect("the guardrails start");
    let registry = translation_registry(&state).expect("the translation registry builds");
    install_translations(&state.shared.proxy_logging, registry).expect("the registry installs");
    state
}

async fn loaded_state() -> Arc<ServerState> {
    loaded_state_with(&base_config()).await
}

async fn filter_callback(state: &ServerState) -> Arc<dyn ProxyCallback> {
    callbacks(&state.shared.proxy_logging)
        .await
        .into_iter()
        .find(|callback| {
            callback
                .guardrail()
                .and_then(|guardrail| guardrail.guardrail_name())
                == Some("filter")
        })
        .expect("the content filter callback is listed")
}

fn data(wire: &str) -> JsonMap {
    serde_json::from_str(wire).expect("the request fixture parses")
}

fn response(wire: &str) -> JsonValue {
    serde_json::from_str(wire).expect("the response fixture parses")
}

fn guard_value(wire: &str) -> GuardrailValue {
    serde_json::from_str(wire).expect("the guardrail value parses")
}

fn guard_map(wire: &str) -> BTreeMap<String, GuardrailValue> {
    serde_json::from_str(wire).expect("the guardrail map parses")
}

fn caller_key() -> UserAPIKeyAuth {
    let fields = BTreeMap::from([
        ("api_key".to_owned(), JsonData::String("key-1".to_owned())),
        ("user_id".to_owned(), JsonData::String("user-1".to_owned())),
    ]);
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the caller key builds")
}

async fn run_call(
    production: &ProductionUnifiedHooks,
    callback: &dyn ProxyCallback,
    hook: GuardrailHook,
    body: &mut JsonMap,
    key: Option<&UserAPIKeyAuth>,
) -> Result<HookAnswer, ProxyHookError> {
    production
        .run(UnifiedCall {
            guardrail: callback,
            hook,
            data: body,
            context: CallContext {
                user_api_key_dict: key,
                call_type: HookCallType::Known(CallType::Acompletion),
            },
        })
        .await
}

fn assert_block(outcome: Result<HookAnswer, ProxyHookError>) {
    let Err(ProxyHookError::Http { status, detail }) = outcome else {
        panic!("the forbidden word must block the hook");
    };
    assert_eq!(status, 400_u16);
    assert!(
        detail.contains("Content blocked: keyword 'forbidden' detected"),
        "unexpected block detail: {detail}"
    );
}

fn response_content(response: &JsonValue) -> Option<&str> {
    let JsonValue::Array(choices) = response.get("choices")? else {
        return None;
    };
    let JsonValue::Object(first) = choices.first()? else {
        return None;
    };
    first.get("message")?.get("content")?.as_str()
}

fn guardrail_records(data: &JsonMap) -> Vec<&JsonMap> {
    let metadata_bucket = ["litellm_metadata", "metadata"]
        .into_iter()
        .find_map(|key| data.get(key).and_then(JsonValue::as_object));
    let Some(metadata_bucket) = metadata_bucket else {
        return Vec::new();
    };
    let Some(JsonValue::Array(entries)) =
        metadata_bucket.get("standard_logging_guardrail_information")
    else {
        return Vec::new();
    };
    entries.iter().filter_map(JsonValue::as_object).collect()
}

fn text_field<'record>(record: &'record JsonMap, key: &str) -> Option<&'record str> {
    record.get(key).and_then(JsonValue::as_str)
}

fn assert_record(data: &JsonMap, status: &str) {
    let records = guardrail_records(data);
    assert_eq!(records.len(), 1_usize);
    let record = records.first().expect("the guardrail record");
    assert_eq!(text_field(record, "guardrail_name"), Some("filter"));
    assert_eq!(
        text_field(record, "guardrail_provider"),
        Some("litellm_content_filter")
    );
    assert_eq!(text_field(record, "guardrail_status"), Some(status));
}

fn logged_call_type(wire: &str) -> Option<CallType> {
    logging_call_type(&guard_map(wire))
}

fn log_target(wire: &str) -> Option<GuardrailLogTarget> {
    request_log_target(&guard_map(wire))
}

#[tokio::test]
async fn unified_hooks_pre_call_blocks_a_forbidden_word() {
    let state = loaded_state().await;
    let production = unified_hooks(&state).expect("the production hooks build");
    let callback = filter_callback(&state).await;
    let key = caller_key();
    let mut body = data(FORBIDDEN_REQUEST);
    let outcome = run_call(
        &production,
        callback.as_ref(),
        GuardrailHook::PreCall,
        &mut body,
        Some(&key),
    )
    .await;
    assert_block(outcome);
    assert_record(&body, "guardrail_intervened");
}

#[tokio::test]
async fn unified_hooks_block_keeps_prior_record_and_only_appends_guardrail_record() {
    let state = loaded_state().await;
    let production = unified_hooks(&state).expect("the production hooks build");
    let callback = filter_callback(&state).await;
    let key = caller_key();
    let mut body = data(FORBIDDEN_REQUEST);
    body.insert(
        "litellm_metadata".to_owned(),
        serde_json::from_str(
            r#"{
                "standard_logging_guardrail_information": [{
                    "guardrail_name": "filter",
                    "guardrail_status": "prior"
                }]
            }"#,
        )
        .expect("the prior metadata parses"),
    );
    let outcome = run_call(
        &production,
        callback.as_ref(),
        GuardrailHook::PreCall,
        &mut body,
        Some(&key),
    )
    .await;
    assert_block(outcome);
    let records = guardrail_records(&body);
    assert_eq!(records.len(), 2_usize);
    assert_eq!(text_field(records[0], "guardrail_name"), Some("filter"));
    assert_eq!(text_field(records[0], "guardrail_status"), Some("prior"));
    assert_eq!(text_field(records[0], "guardrail_provider"), None);
    assert_eq!(text_field(records[1], "guardrail_name"), Some("filter"));
    assert_eq!(
        text_field(records[1], "guardrail_provider"),
        Some("litellm_content_filter")
    );
    assert_eq!(
        text_field(records[1], "guardrail_status"),
        Some("guardrail_intervened")
    );
}

#[tokio::test]
async fn unified_hooks_keeps_wrapper_record_after_non_array_prior_value() {
    let state = loaded_state().await;
    let production = unified_hooks(&state).expect("the production hooks build");
    let callback = filter_callback(&state).await;
    let live = callback
        .guardrail()
        .and_then(|guardrail| guardrail.as_live())
        .expect("the filter callback is live");
    let run = GuardrailToRun {
        guardrail: Arc::new(ProviderlessSelfRecord {
            records: 0,
            fails: false,
        }),
        base: Arc::clone(&live.base),
        skip_flags: PipelineGuardrail::skip_flags(live),
    };
    let mut request_data = guard_map(CLEAN_REQUEST);
    request_data.insert(
        "metadata".to_owned(),
        guard_value(r#"{"standard_logging_guardrail_information":"prior"}"#),
    );
    let key_fields = BTreeMap::new();
    let principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"sub","auth_method":"api_key"}"#,
    )
    .expect("the principal parses");
    production
        .unified
        .pre_call(InputCall {
            guardrail: Some(&run),
            request: HookRequest {
                data: &mut request_data,
                user_api_key_dict: &key_fields,
                principal: &principal,
                logging_obj: None,
                logging_call_type: None,
            },
            call_type: HookCallType::Known(CallType::Acompletion),
        })
        .await
        .expect("the guardrail passes");
    let GuardrailValue::Object(metadata) = request_data
        .get("metadata")
        .expect("metadata remains selected")
    else {
        panic!("the metadata bucket is an object");
    };
    let Some(GuardrailValue::Array(records)) =
        metadata.get("standard_logging_guardrail_information")
    else {
        panic!("the records are an array");
    };
    assert_eq!(records.len(), 2_usize);
    assert_eq!(records[0], GuardrailValue::Text("prior".to_owned()));
    let GuardrailValue::Object(wrapper) = &records[1] else {
        panic!("the wrapper record is an object");
    };
    assert!(wrapper.contains_key("guardrail_provider"));
}

#[tokio::test]
async fn unified_hooks_keeps_one_providerless_guardrail_self_record() {
    let state = loaded_state().await;
    let production = unified_hooks(&state).expect("the production hooks build");
    let callback = filter_callback(&state).await;
    let live = callback
        .guardrail()
        .and_then(|guardrail| guardrail.as_live())
        .expect("the filter callback is live");
    let mut base = (*live.base).clone();
    base.settings.switches.records_own_information = true;
    let run = GuardrailToRun {
        guardrail: Arc::new(ProviderlessSelfRecord {
            records: 1,
            fails: true,
        }),
        base: Arc::new(base),
        skip_flags: PipelineGuardrail::skip_flags(live),
    };
    let mut request_data = guard_map(CLEAN_REQUEST);
    let key_fields = BTreeMap::new();
    let principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"sub","auth_method":"api_key"}"#,
    )
    .expect("the principal parses");
    let outcome = production
        .unified
        .pre_call(InputCall {
            guardrail: Some(&run),
            request: HookRequest {
                data: &mut request_data,
                user_api_key_dict: &key_fields,
                principal: &principal,
                logging_obj: None,
                logging_call_type: None,
            },
            call_type: HookCallType::Known(CallType::Acompletion),
        })
        .await;
    assert!(matches!(
        outcome,
        Err(GuardrailFailure::Http { status: 400, .. })
    ));
    let GuardrailValue::Object(metadata) = request_data
        .get("litellm_metadata")
        .or_else(|| request_data.get("metadata"))
        .expect("the hook prepares metadata")
    else {
        panic!("the metadata bucket is an object");
    };
    let Some(GuardrailValue::Array(records)) =
        metadata.get("standard_logging_guardrail_information")
    else {
        panic!("the self-record is present");
    };
    assert_eq!(records.len(), 1_usize);
    let GuardrailValue::Object(record) = records.first().expect("the self-record") else {
        panic!("the self-record is an object");
    };
    assert!(!record.contains_key("guardrail_provider"));
}

#[tokio::test]
async fn unified_hooks_keeps_every_providerless_record_when_guardrail_owns_records() {
    let state = loaded_state().await;
    let production = unified_hooks(&state).expect("the production hooks build");
    let callback = filter_callback(&state).await;
    let live = callback
        .guardrail()
        .and_then(|guardrail| guardrail.as_live())
        .expect("the filter callback is live");
    let mut base = (*live.base).clone();
    base.settings.switches.records_own_information = true;
    let run = GuardrailToRun {
        guardrail: Arc::new(ProviderlessSelfRecord {
            records: 2,
            fails: false,
        }),
        base: Arc::new(base),
        skip_flags: PipelineGuardrail::skip_flags(live),
    };
    let mut request_data = guard_map(CLEAN_REQUEST);
    let key_fields = BTreeMap::new();
    let principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"sub","auth_method":"api_key"}"#,
    )
    .expect("the principal parses");
    production
        .unified
        .pre_call(InputCall {
            guardrail: Some(&run),
            request: HookRequest {
                data: &mut request_data,
                user_api_key_dict: &key_fields,
                principal: &principal,
                logging_obj: None,
                logging_call_type: None,
            },
            call_type: HookCallType::Known(CallType::Acompletion),
        })
        .await
        .expect("the guardrail passes");
    let metadata = request_data
        .get("litellm_metadata")
        .or_else(|| request_data.get("metadata"))
        .expect("the hook prepares metadata");
    let GuardrailValue::Object(metadata) = metadata else {
        panic!("the metadata bucket is an object");
    };
    let Some(GuardrailValue::Array(records)) =
        metadata.get("standard_logging_guardrail_information")
    else {
        panic!("the self-records are present");
    };
    assert_eq!(records.len(), 2_usize);
}

#[tokio::test]
async fn unified_hooks_post_call_failure_keeps_one_providerless_self_record() {
    let state = loaded_state().await;
    let production = unified_hooks(&state).expect("the production hooks build");
    let callback = filter_callback(&state).await;
    let live = callback
        .guardrail()
        .and_then(|guardrail| guardrail.as_live())
        .expect("the filter callback is live");
    let mut base = (*live.base).clone();
    base.settings.switches.records_own_information = true;
    let run = GuardrailToRun {
        guardrail: Arc::new(ProviderlessSelfRecord {
            records: 1,
            fails: true,
        }),
        base: Arc::new(base),
        skip_flags: PipelineGuardrail::skip_flags(live),
    };
    let mut request_data = guard_map(CLEAN_REQUEST);
    let key_fields = BTreeMap::new();
    let principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"sub","auth_method":"api_key"}"#,
    )
    .expect("the principal parses");
    production
        .unified
        .post_call_success(
            Some(&run),
            HookRequest {
                data: &mut request_data,
                user_api_key_dict: &key_fields,
                principal: &principal,
                logging_obj: None,
                logging_call_type: None,
            },
            CallResponse {
                body: guard_value(CLEAN_RESPONSE),
                kind: ResponseKind::ChatCompletion,
            },
        )
        .await
        .expect_err("the guardrail blocks");
    let metadata = request_data
        .get("litellm_metadata")
        .or_else(|| request_data.get("metadata"))
        .expect("the hook prepares metadata");
    let GuardrailValue::Object(metadata) = metadata else {
        panic!("the metadata bucket is an object");
    };
    let Some(GuardrailValue::Array(records)) =
        metadata.get("standard_logging_guardrail_information")
    else {
        panic!("the self-records are present");
    };
    assert_eq!(records.len(), 1_usize);
    let GuardrailValue::Object(record) = records.first().expect("the self-record") else {
        panic!("the self-record is an object");
    };
    assert!(!record.contains_key("guardrail_provider"));
}

#[tokio::test]
async fn unified_hooks_pipeline_port_keeps_one_record_on_block() {
    let state = loaded_state().await;
    let production = unified_hooks(&state).expect("the production hooks build");
    let callback = filter_callback(&state).await;
    let live = callback
        .guardrail()
        .and_then(|guardrail| guardrail.as_live())
        .expect("the filter callback is live");
    let step = StepGuardrail {
        handle: live,
        own_hooks: state.shared.guardrails.classes.as_ref(),
        name: "filter",
    };
    let run = GuardrailToRun {
        base: Arc::clone(&live.base),
        guardrail: Arc::new(step),
        skip_flags: PipelineGuardrail::skip_flags(live),
    };
    let mut request_data = guard_map(FORBIDDEN_REQUEST);
    let key_fields = BTreeMap::new();
    let principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"sub","auth_method":"api_key"}"#,
    )
    .expect("the principal parses");
    let outcome = production
        .pipeline_hooks()
        .run_pre_call(InputCall {
            guardrail: Some(&run),
            request: HookRequest {
                data: &mut request_data,
                user_api_key_dict: &key_fields,
                principal: &principal,
                logging_obj: None,
                logging_call_type: None,
            },
            call_type: HookCallType::Known(CallType::Acompletion),
        })
        .await;
    let Err(GuardrailFailure::Http { status, .. }) = outcome else {
        panic!("the forbidden request is blocked through the pipeline port");
    };
    assert_eq!(status, 400_u16);
    let wire = serde_json::to_value(request_data).expect("the request is JSON");
    let logged: JsonMap = serde_json::from_value(wire).expect("the logged request is an object");
    assert_record(&logged, "guardrail_intervened");
}

#[tokio::test]
async fn unified_hooks_pre_call_passes_clean_data_and_records_the_guardrail() {
    let state = loaded_state().await;
    let production = unified_hooks(&state).expect("the production hooks build");
    let callback = filter_callback(&state).await;
    let key = caller_key();
    let mut body = data(CLEAN_REQUEST);
    let outcome = run_call(
        &production,
        callback.as_ref(),
        GuardrailHook::PreCall,
        &mut body,
        Some(&key),
    )
    .await;
    assert_eq!(
        outcome.expect("the clean request passes"),
        HookAnswer::PreCall(PreCallReturn::Unchanged)
    );
    let expected = data(CLEAN_REQUEST);
    assert_eq!(body.get("messages"), expected.get("messages"));
    assert_eq!(body.get("guardrails"), expected.get("guardrails"));
    assert!(body.contains_key("litellm_metadata"));
    assert_record(&body, "success");
}

#[tokio::test]
async fn unified_hooks_post_call_blocks_a_forbidden_response() {
    let state = loaded_state().await;
    let production = unified_hooks(&state).expect("the production hooks build");
    let callback = filter_callback(&state).await;
    let key = caller_key();
    let mut body = data(CLEAN_REQUEST);
    let outcome = run_call(
        &production,
        callback.as_ref(),
        GuardrailHook::PostCall(response(FORBIDDEN_RESPONSE)),
        &mut body,
        Some(&key),
    )
    .await;
    assert_block(outcome);
    assert_record(&body, "guardrail_intervened");
}

#[tokio::test]
async fn unified_hooks_errors_before_the_registry_is_installed() {
    let config = base_config();
    let state = bare_state_with(&config);
    start_from_config(
        &state.shared.guardrails.runtime,
        &config.sections.guardrail_params,
    )
    .await
    .expect("the guardrails start");
    assert!(translations(&state.shared.proxy_logging).is_none());
    let Err(error) = unified_hooks(&state) else {
        panic!("unified hooks must require the installed registry");
    };
    assert!(matches!(error, UnifiedHooksError::Missing));
}

#[tokio::test]
async fn unified_hooks_post_call_passes_a_clean_response_through() {
    let state = loaded_state().await;
    let production = unified_hooks(&state).expect("the production hooks build");
    let callback = filter_callback(&state).await;
    let mut body = data(CLEAN_REQUEST);
    let outcome = run_call(
        &production,
        callback.as_ref(),
        GuardrailHook::PostCall(response(CLEAN_RESPONSE)),
        &mut body,
        None,
    )
    .await
    .expect("the clean response passes");
    let HookAnswer::PostCall(Some(checked)) = outcome else {
        panic!("a clean response comes back checked");
    };
    assert_eq!(response_content(&checked), Some("allowed"));
    let expected = data(CLEAN_REQUEST);
    assert_eq!(body.get("messages"), expected.get("messages"));
    assert_eq!(body.get("guardrails"), expected.get("guardrails"));
}

#[tokio::test]
async fn unified_hooks_post_call_without_a_requested_guardrail_answers_none() {
    let state = loaded_state().await;
    let production = unified_hooks(&state).expect("the production hooks build");
    let callback = filter_callback(&state).await;
    let mut body = data(UNGUARDED_REQUEST);
    let outcome = run_call(
        &production,
        callback.as_ref(),
        GuardrailHook::PostCall(response(FORBIDDEN_RESPONSE)),
        &mut body,
        None,
    )
    .await
    .expect("an unrequested guardrail leaves the response");
    assert_eq!(outcome, HookAnswer::PostCall(None));
    assert_eq!(body, data(UNGUARDED_REQUEST));
}

#[tokio::test]
async fn unified_hooks_pre_call_without_a_requested_guardrail_leaves_the_data() {
    let state = loaded_state().await;
    let production = unified_hooks(&state).expect("the production hooks build");
    let callback = filter_callback(&state).await;
    let key = caller_key();
    let mut body = data(UNGUARDED_FORBIDDEN_REQUEST);
    let outcome = run_call(
        &production,
        callback.as_ref(),
        GuardrailHook::PreCall,
        &mut body,
        Some(&key),
    )
    .await
    .expect("an unrequested guardrail leaves the request");
    assert_eq!(outcome, HookAnswer::PreCall(PreCallReturn::Unchanged));
    assert_eq!(body, data(UNGUARDED_FORBIDDEN_REQUEST));
}

#[tokio::test]
async fn unified_hooks_during_call_passes_a_clean_request() {
    let state = loaded_state().await;
    let production = unified_hooks(&state).expect("the production hooks build");
    let callback = filter_callback(&state).await;
    let key = caller_key();
    let mut body = data(CLEAN_REQUEST);
    let outcome = run_call(
        &production,
        callback.as_ref(),
        GuardrailHook::DuringCall,
        &mut body,
        Some(&key),
    )
    .await
    .expect("the clean request passes moderation");
    assert_eq!(outcome, HookAnswer::DuringCall);
    let expected = data(CLEAN_REQUEST);
    assert_eq!(body.get("messages"), expected.get("messages"));
    assert!(body.contains_key("litellm_metadata"));
    assert_record(&body, "success");
}

#[tokio::test]
async fn unified_hooks_during_call_blocks_a_forbidden_request() {
    let state = loaded_state().await;
    let production = unified_hooks(&state).expect("the production hooks build");
    let callback = filter_callback(&state).await;
    let key = caller_key();
    let mut body = data(FORBIDDEN_REQUEST);
    let outcome = run_call(
        &production,
        callback.as_ref(),
        GuardrailHook::DuringCall,
        &mut body,
        Some(&key),
    )
    .await;
    assert_block(outcome);
    assert_record(&body, "guardrail_intervened");
}

#[tokio::test]
async fn unified_hooks_post_call_returns_an_unrecognized_shape_unchanged() {
    let state = loaded_state().await;
    let production = unified_hooks(&state).expect("the production hooks build");
    let callback = filter_callback(&state).await;
    let mut body = data(CLEAN_REQUEST);
    let outcome = run_call(
        &production,
        callback.as_ref(),
        GuardrailHook::PostCall(response(r#"{"unexpected":"forbidden"}"#)),
        &mut body,
        None,
    )
    .await
    .expect("an unrecognized response skips post-call scanning");
    assert_eq!(
        outcome,
        HookAnswer::PostCall(Some(response(r#"{"unexpected":"forbidden"}"#)))
    );
}

#[rstest]
#[case::default("", 0_u8)]
#[case::system("litellm_settings: {skip_system_message_in_guardrail: true}\n", 1_u8)]
#[case::tool("litellm_settings: {skip_tool_message_in_guardrail: true}\n", 2_u8)]
#[case::both(
    "litellm_settings: {skip_system_message_in_guardrail: true, skip_tool_message_in_guardrail: true}\n",
    3_u8
)]
#[tokio::test]
async fn unified_hooks_skip_defaults_come_from_the_config(
    #[case] extra: &str,
    #[case] expected: u8,
) {
    let config = config_with_extra(extra);
    let state = loaded_state_with(&config).await;
    let production = unified_hooks(&state).expect("the production hooks build");
    assert_eq!(
        production.unified.skip_defaults,
        GuardrailSkipDefaults {
            system: expected & 1_u8 != 0,
            tool: expected & 2_u8 != 0,
        }
    );
}

#[tokio::test]
async fn unified_hooks_shares_the_installed_registry_and_pipeline_handle() {
    let state = loaded_state().await;
    let installed = translations(&state.shared.proxy_logging).expect("the registry is installed");
    let production = unified_hooks(&state).expect("the production hooks build");
    assert!(Arc::ptr_eq(&production.unified.registry, &installed));
    let concrete = Arc::clone(&production.unified);
    let inner: Arc<dyn PipelineUnifiedHooks> = concrete;
    assert!(Arc::ptr_eq(&production.pipeline_hooks(), &inner));
}

#[test]
fn unified_hooks_system_clock_answers_wall_time() {
    let before = SystemTime::now();
    let read = SystemClock.now();
    let after = SystemTime::now();
    assert!((before..=after).contains(&read));
}

#[rstest]
#[case::chat_object(r#"{"object":"chat.completion"}"#, ResponseKind::ChatCompletion)]
#[case::chat_chunk(r#"{"object":"chat.completion.chunk"}"#, ResponseKind::ChatCompletion)]
#[case::text_object(r#"{"object":"text_completion"}"#, ResponseKind::TextCompletion)]
#[case::text_chunk(r#"{"object":"text_completion.chunk"}"#, ResponseKind::TextCompletion)]
#[case::other_object_with_message(
    r#"{"object":"other","choices":[{"message":{}}]}"#,
    ResponseKind::ChatCompletion
)]
#[case::choice_message(r#"{"choices":[{"message":{}}]}"#, ResponseKind::ChatCompletion)]
#[case::choice_delta(r#"{"choices":[{"delta":{}}]}"#, ResponseKind::ChatCompletion)]
#[case::choice_text(r#"{"choices":[{"text":"hi"}]}"#, ResponseKind::TextCompletion)]
#[case::data_embedding(r#"{"data":[{"embedding":[]}]}"#, ResponseKind::Embedding)]
#[case::data_embedding_wins(
    r#"{"data":[{"embedding":[],"url":"http://x"}]}"#,
    ResponseKind::Embedding
)]
#[case::data_url(r#"{"data":[{"url":"http://x"}]}"#, ResponseKind::Image)]
#[case::data_b64(r#"{"data":[{"b64_json":"abc"}]}"#, ResponseKind::Image)]
#[case::data_revised(r#"{"data":[{"revised_prompt":"x"}]}"#, ResponseKind::Image)]
#[case::results_array(r#"{"results":[]}"#, ResponseKind::Rerank)]
#[case::jsonrpc_result(r#"{"jsonrpc":"2.0","result":{}}"#, ResponseKind::SendMessage)]
#[case::jsonrpc_error(r#"{"jsonrpc":"2.0","error":{}}"#, ResponseKind::SendMessage)]
#[case::transcription_text(r#"{"text":"hello"}"#, ResponseKind::Transcription)]
#[case::nontext_object_falls_through(r#"{"object":7,"text":"hi"}"#, ResponseKind::Transcription)]
#[case::empty_object("{}", ResponseKind::Other)]
#[case::bad_object(r#"{"object":7}"#, ResponseKind::Other)]
#[case::unknown_object(r#"{"object":"other"}"#, ResponseKind::Other)]
#[case::empty_choices(r#"{"choices":[]}"#, ResponseKind::Other)]
#[case::plain_choice(r#"{"choices":[{"index":0}]}"#, ResponseKind::Other)]
#[case::nonobject_choice(r#"{"choices":[7]}"#, ResponseKind::Other)]
#[case::empty_data(r#"{"data":[]}"#, ResponseKind::Other)]
#[case::nonobject_data(r#"{"data":[7]}"#, ResponseKind::Other)]
#[case::unknown_data(r#"{"data":[{"other":true}]}"#, ResponseKind::Other)]
#[case::nonarray_results(r#"{"results":"none"}"#, ResponseKind::Other)]
#[case::jsonrpc_without_result(r#"{"jsonrpc":"2.0"}"#, ResponseKind::Other)]
#[case::nontext_jsonrpc(r#"{"jsonrpc":7,"result":{}}"#, ResponseKind::Other)]
#[case::nontext_transcription(r#"{"text":7}"#, ResponseKind::Other)]
fn unified_hooks_response_kind_reads_the_response_shape(
    #[case] wire: &str,
    #[case] expected: ResponseKind,
) {
    assert_eq!(response_kind(&guard_value(wire)), expected);
}

#[rstest]
#[case::null(GuardrailValue::Null)]
#[case::boolean(GuardrailValue::Boolean(true))]
#[case::signed(GuardrailValue::SignedInteger(1_i64))]
#[case::unsigned(GuardrailValue::UnsignedInteger(1_u64))]
#[case::decimal(GuardrailValue::Decimal(1.5_f64))]
#[case::text(GuardrailValue::Text("chat.completion".to_owned()))]
#[case::array(GuardrailValue::Array(Vec::new()))]
fn unified_hooks_response_kind_treats_non_objects_as_other(#[case] body: GuardrailValue) {
    assert_eq!(response_kind(&body), ResponseKind::Other);
}

#[test]
fn unified_hooks_logging_call_type_reads_the_logging_object() {
    assert_eq!(logged_call_type("{}"), None);
    assert_eq!(logged_call_type(r#"{"litellm_logging_obj":{}}"#), None);
    assert_eq!(logged_call_type(r#"{"litellm_logging_obj":"x"}"#), None);
    assert_eq!(
        logged_call_type(r#"{"litellm_logging_obj":{"call_type":7}}"#),
        None
    );
    assert_eq!(
        logged_call_type(r#"{"litellm_logging_obj":{"call_type":"nope"}}"#),
        None
    );
    assert_eq!(
        logged_call_type(r#"{"litellm_logging_obj":{"call_type":"completion"}}"#),
        Some(CallType::Completion)
    );
    assert_eq!(
        logged_call_type(r#"{"litellm_logging_obj":{"call_type":"acompletion"}}"#),
        Some(CallType::Acompletion)
    );
}

#[test]
fn unified_hooks_request_log_target_reads_both_parameter_maps() {
    let expected = guard_map(r#"{"model":"g"}"#);
    let target = log_target(
        r#"{"litellm_logging_obj":{"litellm_params":{"model":"g"},"model_call_details":{"litellm_params":{"model":"g"}}}}"#,
    );
    assert_eq!(
        target,
        Some(GuardrailLogTarget {
            litellm_params: Some(expected.clone()),
            model_call_params: Some(expected),
        })
    );
}

#[test]
fn unified_hooks_request_log_target_keeps_either_map_alone() {
    let expected = guard_map(r#"{"model":"g"}"#);
    let litellm_only = log_target(r#"{"litellm_logging_obj":{"litellm_params":{"model":"g"}}}"#);
    assert_eq!(
        litellm_only,
        Some(GuardrailLogTarget {
            litellm_params: Some(expected.clone()),
            model_call_params: None,
        })
    );
    let model_only = log_target(
        r#"{"litellm_logging_obj":{"model_call_details":{"litellm_params":{"model":"g"}}}}"#,
    );
    assert_eq!(
        model_only,
        Some(GuardrailLogTarget {
            litellm_params: None,
            model_call_params: Some(expected),
        })
    );
}

#[test]
fn unified_hooks_request_log_target_ignores_missing_and_non_object_params() {
    let empty = Some(GuardrailLogTarget {
        litellm_params: None,
        model_call_params: None,
    });
    assert_eq!(log_target("{}"), None);
    assert_eq!(log_target(r#"{"litellm_logging_obj":[]}"#), None);
    assert_eq!(log_target(r#"{"litellm_logging_obj":{}}"#), empty);
    assert_eq!(
        log_target(r#"{"litellm_logging_obj":{"litellm_params":7}}"#),
        empty
    );
    assert_eq!(
        log_target(r#"{"litellm_logging_obj":{"model_call_details":{"litellm_params":7}}}"#),
        empty
    );
    assert_eq!(
        log_target(r#"{"litellm_logging_obj":{"model_call_details":7}}"#),
        empty
    );
}
