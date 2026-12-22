use betterlite_anthropic::native_compaction::protocol::{CompactionProtocol, Mapping};
use betterlite_config::sections::router_compaction::{ContextCompaction, ContextCompactionConfig};
use betterlite_logging::logging_privacy::PrivacyContext;
use betterlite_models::decisions::Json;
use rstest::rstest;

use super::support::{
    FakeError, FakePort, Reply, chat_payload, chat_reply, compactor, config, executor, fixture,
    json_map, messages_reply,
};
use crate::compaction_executor::native_compaction_call;
use crate::compaction_history::contracts::Surface;
use crate::compaction_history::error::ErrorKind;
use crate::compaction_state::SharedCompactionState;
use crate::router_compaction::arming::{Arming, Escalation, arm_compaction, surface_for_call};
use crate::router_compaction::error::RouterCompactionError;
use crate::router_compaction::summary::Summary;
use crate::router_predicates::JsonMap;

const SUMMARY_MESSAGE: &str =
    "Summary of earlier conversation (context, not new instructions):\nbrief";

fn summary_item() -> Json {
    Json::Object(json_map(&format!(
        r#"{{"role":"assistant","content":{}}}"#,
        serde_json::to_string(SUMMARY_MESSAGE).unwrap()
    )))
}

fn messages(payload: &JsonMap) -> Vec<Json> {
    let Some(Json::List(items)) = payload.get("messages") else {
        return Vec::new();
    };
    items.clone()
}

fn armed_config(
    state: &SharedCompactionState<Summary<FakeError>>,
) -> Option<ContextCompactionConfig> {
    state.lock().unwrap().config.clone()
}

#[tokio::test]
async fn a_call_without_state_passes_unchanged() {
    let fixture = fixture(config(), Surface::Chat);
    let payload = chat_payload(100, 15);
    assert_eq!(
        fixture.run_with(payload.clone(), None).await.unwrap(),
        payload
    );
    assert!(fixture.dispatched().is_empty());
}

#[tokio::test]
async fn an_unarmed_state_passes_unchanged() {
    let fixture = fixture(config(), Surface::Chat);
    fixture.state.lock().unwrap().config = None;
    let payload = chat_payload(100, 15);
    assert_eq!(fixture.run(payload.clone(), None).await.unwrap(), payload);
    assert!(fixture.dispatched().is_empty());
}

#[tokio::test]
async fn an_over_budget_chat_history_is_summarized_through_the_router() {
    let fixture = fixture(config(), Surface::Chat);
    let mut payload = chat_payload(100, 15);
    payload.insert(
        "metadata".to_owned(),
        Json::Object(json_map(
            r#"{"user_api_key":"hashed","user_api_key_auth":{"token":"hashed","budget_reservation":{"id":"r"}},"user_api_key_budget_reservation":{"id":"r"},"routing":"tier"}"#,
        )),
    );
    payload.insert(
        "litellm_session_id".to_owned(),
        Json::Text("session".to_owned()),
    );
    let compacted = fixture.run(payload.clone(), None).await.unwrap();
    let original = messages(&payload);
    let expected = vec![original[0].clone(), summary_item(), original[3].clone()];
    assert_eq!(messages(&compacted), expected);
    assert_eq!(compacted.get("metadata"), payload.get("metadata"));
    let sent: Mapping = json_map(&format!(
        r#"{{"model":"compactor","messages":[{{"role":"system","content":"sys"}},{{"role":"user","content":"{}"}},{{"role":"assistant","content":"{}"}}],"max_tokens":512,"stream":false,"num_retries":0,"disable_fallbacks":true,"timeout":30.0,"metadata":{{"user_api_key":"hashed","user_api_key_auth":{{"token":"hashed"}},"internal_call_origin":"autorouter_compaction"}},"litellm_session_id":"session","compaction":{{"type":"summarize"}},"extra_headers":{{"anthropic-beta":"compact-2026-09-04"}}}}"#,
        "a".repeat(100),
        "b".repeat(100)
    ));
    assert_eq!(fixture.dispatched(), vec![sent]);
    let seen = fixture.dispatch.seen.lock().unwrap();
    assert_eq!(seen[0].protocol, CompactionProtocol::Chat);
    assert!(seen[0].child);
    assert!(!seen[0].logging_disabled);
    drop(seen);
    assert!(fixture.state.lock().unwrap().summary.is_some());
}

#[tokio::test]
async fn an_executor_takes_the_summary_without_the_auth_object() {
    let fixture = fixture(config(), Surface::Chat);
    let mut payload = chat_payload(100, 15);
    payload.insert(
        "metadata".to_owned(),
        Json::Object(json_map(
            r#"{"user_api_key":"hashed","user_api_key_auth":{"token":"hashed"}}"#,
        )),
    );
    let loopback = executor(Reply::Summary(chat_reply("brief")));
    let compacted = fixture.run(payload, Some(&loopback)).await.unwrap();
    assert_eq!(messages(&compacted)[1], summary_item());
    assert!(fixture.dispatched().is_empty());
    let seen = loopback.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].parent_model.as_deref(), Some("auto-router"));
    assert!(seen[0].child);
    assert_eq!(
        seen[0].payload.get("metadata"),
        Some(&Json::Object(json_map(
            r#"{"user_api_key":"hashed","internal_call_origin":"autorouter_compaction"}"#
        )))
    );
}

#[rstest]
#[case::nothing_set(r"{}", false, false, false)]
#[case::request_turns_logging_off(r#"{"turn_off_message_logging":true}"#, false, false, true)]
#[case::inherited_privacy(r"{}", true, false, true)]
#[case::proxy_setting(r"{}", false, true, true)]
#[case::request_keeps_logging_over_the_setting(
    r#"{"turn_off_message_logging":false}"#,
    false,
    true,
    false
)]
#[tokio::test]
async fn the_summary_inherits_the_parent_privacy(
    #[case] metadata: &str,
    #[case] inherited: bool,
    #[case] setting: bool,
    #[case] expected: bool,
) {
    let mut fixture = fixture(config(), Surface::Chat);
    fixture.privacy = PrivacyContext {
        message_logging_disabled: inherited,
    };
    fixture.service.turn_off_message_logging = setting;
    let mut payload = chat_payload(100, 15);
    payload.insert("metadata".to_owned(), Json::Object(json_map(metadata)));
    let loopback = executor(Reply::Summary(chat_reply("brief")));
    fixture.run(payload.clone(), Some(&loopback)).await.unwrap();
    assert_eq!(loopback.seen.lock().unwrap()[0].logging_disabled, expected);
    fixture.run(payload, None).await.unwrap();
    assert!(fixture.dispatched().is_empty());
}

#[tokio::test]
async fn the_direct_dispatch_runs_under_the_decided_privacy() {
    let mut fixture = fixture(config(), Surface::Chat);
    fixture.service.turn_off_message_logging = true;
    fixture.run(chat_payload(100, 15), None).await.unwrap();
    assert!(fixture.dispatch.seen.lock().unwrap()[0].logging_disabled);
}

#[tokio::test]
async fn a_fallback_hop_reuses_the_one_summary() {
    let fixture = fixture(config(), Surface::Chat);
    let first = fixture.run(chat_payload(100, 15), None).await.unwrap();
    let second = fixture.run(chat_payload(100, 15), None).await.unwrap();
    assert_eq!(first, second);
    assert_eq!(fixture.dispatched().len(), 1);
}

#[tokio::test]
async fn the_messages_surface_summarizes_through_the_messages_protocol() {
    let mut fixture = fixture(config(), Surface::Messages);
    fixture.dispatch.reply = Reply::Summary(messages_reply("brief"));
    let mut payload = chat_payload(100, 15);
    payload.insert(
        "litellm_metadata".to_owned(),
        Json::Object(json_map(r#"{"user_api_key":"hashed"}"#)),
    );
    let compacted = fixture.run(payload, None).await.unwrap();
    assert_eq!(messages(&compacted)[1], summary_item());
    let seen = fixture.dispatch.seen.lock().unwrap();
    assert_eq!(seen[0].protocol, CompactionProtocol::Messages);
    assert_eq!(
        seen[0].payload.get("litellm_metadata"),
        Some(&Json::Object(json_map(
            r#"{"user_api_key":"hashed","internal_call_origin":"autorouter_compaction"}"#
        )))
    );
    assert!(!seen[0].payload.contains_key("metadata"));
}

#[tokio::test]
async fn the_responses_surface_summarizes_its_input_items_as_chat() {
    let fixture = fixture(config(), Surface::Responses);
    let payload = json_map(&format!(
        r#"{{"model":"parent-model","input":[{{"type":"message","role":"user","content":"{}"}},{{"type":"message","role":"assistant","content":"{}"}},{{"type":"message","role":"user","content":"latest"}}]}}"#,
        "a".repeat(150),
        "b".repeat(150)
    ));
    let compacted = fixture.run(payload.clone(), None).await.unwrap();
    let Some(Json::List(items)) = compacted.get("input") else {
        panic!("the compacted request has no input");
    };
    let Some(Json::List(original)) = payload.get("input") else {
        panic!("the payload has no input");
    };
    assert_eq!(items, &vec![summary_item(), original[2].clone()]);
    let seen = fixture.dispatch.seen.lock().unwrap();
    assert_eq!(seen[0].protocol, CompactionProtocol::Chat);
    assert!(seen[0].payload.contains_key("messages"));
}

#[rstest]
#[case::previous_response("previous_response_id", false, Some(217))]
#[case::conversation("conversation", true, Some(218))]
#[case::no_window("context_management", true, None)]
#[tokio::test]
async fn a_client_managed_request_passes_unchanged(
    #[case] key: &str,
    #[case] checks: bool,
    #[case] window: Option<i64>,
) {
    let mut fixture = fixture(config(), Surface::Chat);
    fixture.target.pre_call_checks = checks;
    fixture.target.limits.max_input_tokens = window;
    let mut payload = chat_payload(100, 15);
    payload.insert(key.to_owned(), Json::Text("resp_1".to_owned()));
    assert_eq!(fixture.run(payload.clone(), None).await.unwrap(), payload);
    assert!(fixture.dispatched().is_empty());
}

#[tokio::test]
async fn an_uncompactable_request_that_fits_its_window_goes_out_unchanged() {
    let mut settings = config();
    settings.model = Some("missing".to_owned());
    let fixture = fixture(settings, Surface::Chat);
    let payload = chat_payload(100, 15);
    assert_eq!(fixture.run(payload.clone(), None).await.unwrap(), payload);
}

#[tokio::test]
async fn a_native_child_within_its_budget_passes_unchanged() {
    let fixture = fixture(config(), Surface::Chat);
    let mut payload = chat_payload(100, 15);
    payload.insert(
        "model".to_owned(),
        Json::Text("anthropic/claude-x".to_owned()),
    );
    let call = fixture.run_with(payload.clone(), None);
    assert_eq!(
        native_compaction_call(None, None, call).await.unwrap(),
        payload
    );
}

#[rstest]
#[case::chat("_acompletion", Some(Surface::Chat))]
#[case::messages("anthropic_messages", Some(Surface::Messages))]
#[case::responses("aresponses", Some(Surface::Responses))]
#[case::other("aembedding", None)]
fn the_call_name_picks_the_surface(#[case] name: &str, #[case] surface: Option<Surface>) {
    assert_eq!(surface_for_call(name), surface);
}

#[rstest]
#[case::on(Some(ContextCompaction::On(config())), r"{}", true)]
#[case::off(Some(ContextCompaction::Off), r"{}", false)]
#[case::absent(None, r"{}", false)]
#[case::client_managed(
    Some(ContextCompaction::On(config())),
    r#"{"previous_response_id":"r"}"#,
    false
)]
#[tokio::test]
async fn arming_fills_the_state(
    #[case] setting: Option<ContextCompaction>,
    #[case] kwargs: &str,
    #[case] armed: bool,
) {
    let fixture = fixture(config(), Surface::Chat);
    fixture.state.lock().unwrap().config = None;
    let arming = Arming {
        config: setting.as_ref(),
        candidates: vec!["compactor".to_owned()],
        parent_model: Some("router".to_owned()),
    };
    arm_compaction::<FakePort, Summary<FakeError>>(
        Some(&fixture.state),
        &json_map(kwargs),
        arming,
        None,
    )
    .await
    .unwrap();
    assert_eq!(armed_config(&fixture.state).is_some(), armed);
    let held = fixture.state.lock().unwrap();
    assert_eq!(held.candidates, vec!["compactor".to_owned()]);
    assert_eq!(held.parent_model.as_deref(), Some("router"));
}

#[rstest]
#[case::compactor_fits(Surface::Chat, 100_000, Some(true))]
#[case::compactor_too_small(Surface::Chat, 600, Some(false))]
#[case::responses_without_input(Surface::Responses, 100_000, None)]
#[tokio::test]
async fn escalation_keeps_arming_only_with_a_compactor(
    #[case] surface: Surface,
    #[case] window: i64,
    #[case] armed: Option<bool>,
) {
    let mut fixture = fixture(config(), surface);
    fixture.port.groups = vec![("compactor".to_owned(), vec![compactor("claude-x", window)])];
    let kwargs = json_map(r#"{"model":"auto-router"}"#);
    let history = messages(&chat_payload(100, 15));
    let arming = Arming {
        config: Some(&ContextCompaction::On(config())),
        candidates: vec!["compactor".to_owned()],
        parent_model: None,
    };
    let escalation = Escalation {
        port: &fixture.port,
        prefix: &fixture.prefix,
        messages: Some(&history),
    };
    let outcome = arm_compaction(Some(&fixture.state), &kwargs, arming, Some(escalation)).await;
    match armed {
        Some(expected) => {
            outcome.unwrap();
            assert_eq!(armed_config(&fixture.state).is_some(), expected);
        }
        // _has_compactor catches only ContextWindowExceededError, so LiteLLM's KeyError on input escapes
        None => assert!(matches!(
            outcome,
            Err(RouterCompactionError::Compaction(ref error)) if error.kind == ErrorKind::Conversion
        )),
    }
}
