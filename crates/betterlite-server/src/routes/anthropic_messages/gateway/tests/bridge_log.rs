#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::deployment_catalog::GroupAlias;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_core::api::messages_compaction::dispatch::{
    CompactCall, ContextEditor as _, EditCall, EditorOutcome,
};
use betterlite_core::stream_log_assembly::LoggedStreamAssembler;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::parked_stream::{ParkedArgs, StreamCompletion};
use betterlite_logging::logging_streams::assembler::ChatStreamAssembler;
use betterlite_logging::logging_success::assembled::FINAL_STREAM_DISPATCH_MARKER;
use betterlite_logging::passthrough_stream_lifecycle::ports::StreamWork;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_vertex::gemini_response::logging::transform;
use futures_util::StreamExt as _;
use rstest::rstest;

use super::super::bridge::ports;
use super::{
    COMPLETION, GatewayMessagesDispatch, SUMMARY_COMPLETION, answer_of, answering, chat_config,
    clock, error_of, no_interceptors, object, openai_request, summary_config, text_of,
};
use crate::api::anthropic_messages_routes::tests::support::{CALL_ID, logging_state};
use crate::app::inference::success_logging::tests::recording::record_successes;
use crate::app::inference::success_logging::{SuccessExit, chat_reply};
use crate::messages_call::outcome::{MessagesDispatch as _, MessagesOutcome};
use crate::proxy_logging::failure_ports::tests::{SeenFailures, record_failures};
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::tests::executor_and_shared;
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;

#[derive(Default)]
struct Recorder {
    rows: Mutex<Vec<Arc<LoggerEvent>>>,
}

#[async_trait]
impl CallbackLogger for Recorder {
    fn callback_name(&self) -> &'static str {
        "bridge_recorder"
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.rows.lock().unwrap().push(event);
        Ok(())
    }
}

struct Armed;

impl StreamCompletion for Armed {
    fn complete(&self, _args: ParkedArgs) -> StreamWork {
        panic!("only the deferred stream hook can fire the parked log")
    }
}

pub(super) struct Fixture {
    pub(super) server: Arc<ServerState>,
    pub(super) dispatch: GatewayMessagesDispatch,
    pub(super) state: Arc<Mutex<LoggingState>>,
    seen: Arc<Recorder>,
    pub(super) failures: Arc<SeenFailures>,
}

// the chat bridge serves the row a call names by id, as the router's anthropic_messages call names the row it picked
pub(super) fn routed_request(server: &ServerState, extra: &str) -> JsonMap {
    let model_id = &server.executor.deployments[0].model_id;
    openai_request(&format!(r#","model_info":{{"id":"{model_id}"}}{extra}"#))
}

pub(super) fn fixture(config: &Config) -> Fixture {
    let (executor, mut shared) = executor_and_shared(config, BTreeMap::new(), None);
    shared.stream_assembler = Arc::new(LoggedStreamAssembler {
        chat: ChatStreamAssembler,
        gemini: transform,
    });
    let server = Arc::new(ServerState::new(
        config,
        Arc::new(executor),
        Arc::new(shared),
    ));
    let seen = Arc::new(Recorder::default());
    record_successes(&server, &seen);
    let failures = record_failures(&server);
    let dispatch = GatewayMessagesDispatch::new(&server, no_interceptors(), clock());
    let mut state = logging_state();
    state.call_type = "acompletion".to_owned();
    state.stream_options = Some(Json::Bool(false));
    Fixture {
        server,
        dispatch,
        state: Arc::new(Mutex::new(state)),
        seen,
        failures,
    }
}

impl Fixture {
    pub(super) async fn send(&self, data: JsonMap) -> MessagesOutcome {
        self.dispatch
            .dispatch(data, Some(Arc::clone(&self.state)))
            .await
            .unwrap()
    }

    pub(super) async fn logged(&self) -> Vec<Arc<LoggerEvent>> {
        drain_tasks(&self.server).await;
        self.seen.rows.lock().unwrap().clone()
    }

    fn assert_inner_claim(&self) {
        let held = self.state.lock().unwrap();
        assert_eq!(held.call_type, "anthropic_messages");
        assert!(held.stream_options.is_none());
        assert!(held.deferred.async_success_scheduled);
    }
}

fn assert_chat(response: &Json, content: &str, total: u64) {
    let body: JsonValue = serde_json::to_value(response).unwrap();
    assert_eq!(body["object"], "chat.completion");
    assert_eq!(body["choices"][0]["message"]["content"], content);
    assert_eq!(body["usage"]["total_tokens"], total);
    assert!(body.get("content").is_none());
}

#[tokio::test]
async fn gateway_bridge_log_full_reply() {
    let upstream = answering(COMPLETION);
    let base = format!("http://{}/v1", upstream.address);
    let run = fixture(&chat_config(&base));
    let body = answer_of(run.send(routed_request(&run.server, "")).await);
    assert_eq!(text_of(&body), Some("bridged"));
    assert!(
        !upstream
            .finish()
            .unwrap()
            .body
            .contains("litellm_logging_obj")
    );
    run.assert_inner_claim();
    let outer = SuccessExit::for_server(&run.server).unwrap();
    let later = chat_reply(br#"{"id":"outer"}"#, outer.handler.clock.now()).unwrap();
    outer.log_full_reply(&run.state, later);
    let rows = run.logged().await;
    assert_eq!(rows.len(), 1);
    let payload = &rows[0].payload;
    assert_eq!(payload.litellm_call_id.as_deref(), Some(CALL_ID));
    let response = payload.response.as_ref().unwrap();
    assert_chat(response, "bridged", 8);
    let logged: JsonValue = serde_json::to_value(response).unwrap();
    assert_eq!(logged["id"], "chatcmpl-1");
    assert_eq!(logged["created"], 1_730_000_000_u64);
}

#[tokio::test]
async fn gateway_bridge_log_deferred() {
    let upstream = answering(COMPLETION);
    let base = format!("http://{}/v1", upstream.address);
    let run = fixture(&chat_config(&base));
    run.state.lock().unwrap().deferred.defer_async_logging = true;
    let body = answer_of(run.send(routed_request(&run.server, "")).await);
    assert_eq!(text_of(&body), Some("bridged"));
    upstream.finish().unwrap();
    assert!(run.logged().await.is_empty());
    let held = run.state.lock().unwrap();
    assert_eq!(held.litellm_call_id, CALL_ID);
    assert!(held.deferred.defer_async_logging);
    assert!(!held.deferred.async_success_scheduled);
}

#[tokio::test]
async fn gateway_bridge_log_failure() {
    let run = fixture(&chat_config("http://127.0.0.1:1/v1"));
    let data = openai_request(r#","model_info":"invalid""#);
    let failure = error_of(
        run.dispatch
            .dispatch(data, Some(Arc::clone(&run.state)))
            .await,
    );
    assert_eq!(failure.status(), 400);
    assert!(run.logged().await.is_empty());
    let held = run.state.lock().unwrap();
    assert_eq!(held.litellm_call_id, CALL_ID);
    assert_eq!(held.call_type, "anthropic_messages");
    assert!(!held.deferred.async_success_scheduled);
}

#[tokio::test]
async fn gateway_bridge_log_borrowed() {
    let upstream = answering(COMPLETION);
    let base = format!("http://{}/v1", upstream.address);
    let run = fixture(&chat_config(&base));
    let dispatch = GatewayMessagesDispatch::new(run.server.as_ref(), no_interceptors(), clock());
    let outcome = dispatch
        .dispatch(
            routed_request(&run.server, ""),
            Some(Arc::clone(&run.state)),
        )
        .await
        .unwrap();
    assert_eq!(text_of(&answer_of(outcome)), Some("bridged"));
    upstream.finish().unwrap();
    assert!(run.logged().await.is_empty());
    let held = run.state.lock().unwrap();
    assert_eq!(held.call_type, "anthropic_messages");
    assert_eq!(held.litellm_call_id, CALL_ID);
    assert!(!held.deferred.async_success_scheduled);
}

const FIRST: &str = "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1730000000,\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"bri\"},\"finish_reason\":null}]}\n\n";
const TAIL: &str = concat!(
    "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1730000000,\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"dged\"},\"finish_reason\":null}]}\n\n",
    "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1730000000,\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1730000000,\"model\":\"gpt-4o-mini\",\"choices\":[],\"usage\":{\"prompt_tokens\":31,\"completion_tokens\":4,\"total_tokens\":35}}\n\n",
    "data: [DONE]\n\n"
);

pub(super) async fn streamed(tail: &str, armed: bool) -> (Fixture, String) {
    let upstream = serve(
        reply(
            "200 OK",
            &[("content-type", "text/event-stream")],
            &format!("{FIRST}{tail}"),
        ),
        Duration::ZERO,
    )
    .unwrap();
    let base = format!("http://{}/v1", upstream.address);
    let run = fixture(&chat_config(&base));
    run.state.lock().unwrap().stream = Some(true);
    let MessagesOutcome::Stream { mut source, .. } = run
        .send(routed_request(&run.server, r#","stream":true"#))
        .await
    else {
        panic!("expected the translated stream");
    };
    if armed {
        run.state.lock().unwrap().parked.on_complete = Some(Arc::new(Armed));
    }
    let mut frames = String::new();
    while let Some(item) = source.items.next().await {
        let StreamItem::Bytes(bytes) = item.unwrap() else {
            panic!("expected an Anthropic SSE frame");
        };
        let text = str::from_utf8(&bytes).unwrap();
        if text.contains("message_start") || text.contains("bri") {
            assert!(run.seen.rows.lock().unwrap().is_empty());
            assert!(run.state.lock().unwrap().parked.assembled.is_none());
        }
        frames.push_str(text);
    }
    assert!(frames.contains("message_start"));
    upstream.finish().unwrap();
    (run, frames)
}

#[tokio::test]
async fn gateway_bridge_log_stream() {
    let (run, frames) = streamed(TAIL, false).await;
    assert!(frames.contains("bri"));
    assert!(frames.contains("message_stop"));
    let rows = run.logged().await;
    assert_eq!(rows.len(), 1);
    let payload = &rows[0].payload;
    assert_eq!(payload.litellm_call_id.as_deref(), Some(CALL_ID));
    assert_chat(payload.response.as_ref().unwrap(), "bridged", 35);
    let held = run.state.lock().unwrap();
    let message_id = held.streamed_anthropic_message_id.as_ref().unwrap();
    assert!(frames.contains(message_id));
    let options: Json = serde_json::from_str(r#"{"include_usage":true}"#).unwrap();
    assert_eq!(held.stream_options, Some(options));
    assert!(held.parked.assembled.is_none());
    assert_eq!(
        held.model_call_details.get(FINAL_STREAM_DISPATCH_MARKER),
        Some(&Json::Bool(true))
    );
}

#[tokio::test]
async fn gateway_bridge_log_parked() {
    let (run, frames) = streamed(TAIL, true).await;
    assert!(frames.contains("message_stop"));
    assert!(run.logged().await.is_empty());
    let held = run.state.lock().unwrap();
    assert_eq!(held.litellm_call_id, CALL_ID);
    let parked = held.parked.assembled.as_ref().unwrap();
    assert_eq!(parked.cache_hit, Some(false));
    assert_chat(&parked.response, "bridged", 35);
    assert!(
        !held
            .model_call_details
            .contains_key(FINAL_STREAM_DISPATCH_MARKER)
    );
}

#[rstest]
#[case::ordinary(false)]
#[case::armed(true)]
#[tokio::test]
async fn gateway_bridge_log_interrupted(#[case] armed: bool) {
    let (run, frames) = streamed("data: invalid\n\n", armed).await;
    assert!(frames.contains("event: error"), "{frames}");
    assert!(run.logged().await.is_empty());
    assert!(run.state.lock().unwrap().parked.assembled.is_none());
}

pub(super) fn summary_fixture(
    base: &str,
    summary_base: &str,
    declared: Option<&str>,
    alias: Option<&str>,
) -> Fixture {
    let mut config = summary_config(base, summary_base);
    config.model_list[1].litellm_params.api_base = declared.map(str::to_owned);
    // Keep an undeclared summary base on the mock through the SDK fallback.
    config.sections.resource_sdk_settings.api_base = Some(summary_base.to_owned());
    if let Some(name) = alias {
        config
            .sections
            .summary_model_access
            .context_management_summary_model = Some(name.to_owned());
        config.sections.deployment_catalog.model_group_alias.insert(
            name.to_owned(),
            GroupAlias {
                model: "summary-deployment".to_owned(),
                hidden: false,
            },
        );
    }
    fixture(&config)
}

#[rstest]
#[case::group(None, Some(""))]
#[case::alias(Some("compact-alias"), Some("?revision=2"))]
#[case::undeclared_base(None, None)]
#[tokio::test]
async fn gateway_bridge_log_summary(#[case] alias: Option<&str>, #[case] suffix: Option<&str>) {
    let main = answering(COMPLETION);
    let summary = answering(SUMMARY_COMPLETION);
    let base = format!("http://{}/v1", main.address);
    let summary_base = format!("http://{}/v1", summary.address);
    let declared = suffix.map(|tail| format!("{summary_base}{tail}"));
    let run = summary_fixture(&base, &summary_base, declared.as_deref(), alias);
    let history = "hello world ".repeat(30_000);
    let main_id = &run.server.executor.deployments[0].model_id;
    let data = object(&format!(
        r#"{{"model":"openai/gpt-4o-mini","max_tokens":16,"messages":[{{"role":"user","content":"{history}"}}],"model_info":{{"id":"{main_id}"}},"litellm_metadata":{{"user_api_key":"caller-hash","user_api_key_end_user_id":"end-user","user_api_key_team_id":"team-1","unrelated":"ignore"}},"context_management":{{"edits":[{{"type":"compact_20260112","trigger":{{"type":"input_tokens","value":50000}}}}]}}}}"#
    ));
    let body = answer_of(run.send(data).await);
    assert_eq!(body["content"][0]["content"], "condensed");
    assert!(main.finish().unwrap().body.contains("condensed"));
    let sent = summary.finish().unwrap();
    let wire = object(&sent.body);
    assert_eq!(wire["model"], "gpt-4o-mini");
    // B004's empty executor catalog filters user from the provider body even when the log carries it.
    assert!(!wire.contains_key("user"));
    assert_eq!(wire["max_tokens"], 4096_u64);
    assert!(!sent.body.contains("caller-hash"));
    let rows = run.logged().await;
    assert_eq!(rows.len(), 2);
    let parent = rows
        .iter()
        .find(|row| row.payload.litellm_call_id.as_deref() == Some(CALL_ID))
        .unwrap();
    assert_chat(parent.payload.response.as_ref().unwrap(), "bridged", 8);
    let child = rows
        .iter()
        .find(|row| row.payload.call_type == "acompletion")
        .unwrap();
    let model_id = &run.server.executor.deployments[1].model_id;
    assert_summary(
        child,
        model_id,
        declared.as_deref(),
        alias,
        Some("end-user"),
    );
}

fn assert_summary_deployment(
    child: &LoggerEvent,
    metadata: &JsonValue,
    model_id: &str,
    base: Option<&str>,
    alias: Option<&str>,
) {
    let group = alias.unwrap_or("summary-deployment");
    assert_eq!(child.payload.model_group.as_deref(), Some(group));
    assert_eq!(child.payload.model, "openai/gpt-4o-mini");
    assert_eq!(child.payload.api_base, base.unwrap_or_default());
    assert_eq!(child.payload.custom_llm_provider.as_deref(), Some("openai"));
    assert_eq!(child.payload.model_id.as_deref(), Some(model_id));
    assert_eq!(metadata["model_group"], group);
    assert_eq!(
        metadata.get("model_group_alias"),
        Some(&JsonValue::from(alias))
    );
    assert_eq!(metadata["deployment"], "openai/gpt-4o-mini");
    assert_eq!(metadata["deployment_model_name"], "summary-deployment");
    assert_eq!(metadata.get("api_base"), Some(&JsonValue::from(base)));
    assert_eq!(metadata["model_info"]["id"], model_id);
}

fn assert_summary(
    child: &LoggerEvent,
    model_id: &str,
    base: Option<&str>,
    alias: Option<&str>,
    user: Option<&str>,
) {
    assert_eq!(child.payload.call_type, "acompletion");
    assert_ne!(child.payload.litellm_call_id.as_deref().unwrap(), CALL_ID);
    let metadata: JsonValue = serde_json::to_value(child.litellm_metadata.as_ref()).unwrap();
    assert_summary_deployment(child, &metadata, model_id, base, alias);
    assert_eq!(child.payload.prompt_tokens, 123);
    assert_eq!(child.payload.completion_tokens, 7);
    assert_eq!(child.payload.total_tokens, 130);
    let parameters: JsonValue = serde_json::to_value(&child.payload.model_parameters).unwrap();
    assert_eq!(parameters["max_tokens"], 4096_u64);
    let expected_user = user.map(JsonValue::from);
    assert_eq!(parameters.get("user"), expected_user.as_ref());
    assert_eq!(
        metadata.get("user_api_key_end_user_id"),
        expected_user.as_ref()
    );
    assert_eq!(metadata["user_api_key"], "caller-hash");
    assert_eq!(metadata["user_api_key_team_id"], "team-1");
    assert!(!child.litellm_metadata.contains_key("unrelated"));
    assert_chat(
        child.payload.response.as_ref().unwrap(),
        "<summary>condensed</summary>",
        130,
    );
}

#[tokio::test]
async fn gateway_bridge_log_direct() {
    let summary = answering(SUMMARY_COMPLETION);
    let base = format!("http://{}/v1", summary.address);
    let run = fixture(&summary_config("http://127.0.0.1:1/v1", &base));
    let (_, editor) = ports(&run.dispatch.parts).unwrap();
    let history = "hello world ".repeat(30_000);
    let messages =
        serde_json::from_str(&format!(r#"[{{"role":"user","content":"{history}"}}]"#)).unwrap();
    let metadata = serde_json::from_str(
        r#"{"user_api_key":"caller-hash","user_api_key_team_id":"team-1","unrelated":"ignore"}"#,
    )
    .unwrap();
    let call = CompactCall {
        model: "openai/gpt-4o-mini",
        messages,
        tools: None,
        system: None,
        edit_spec: serde_json::from_str(
            r#"{"type":"compact_20260112","trigger":{"type":"input_tokens","value":50000}}"#,
        )
        .unwrap(),
        litellm_metadata: Some(&metadata),
        llm_router: None,
        user_api_key_auth: None,
    };
    let EditorOutcome::Polyfilled(result) = editor.edit(EditCall::Compact(call)).await.unwrap()
    else {
        panic!("expected the direct compact editor");
    };
    assert_eq!(
        result.compaction_block.unwrap().content.as_deref(),
        Some("condensed")
    );
    let sent = summary.finish().unwrap();
    assert!(!sent.body.contains("caller-hash"));
    assert!(!object(&sent.body).contains_key("user"));
    let rows = run.logged().await;
    assert_eq!(rows.len(), 1);
    let model_id = &run.server.executor.deployments[1].model_id;
    assert_summary(&rows[0], model_id, Some(&base), None, None);
}
