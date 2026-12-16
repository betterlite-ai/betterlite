#![cfg(test)]

use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::records::{
    CallSettings, MessagesNativeCallResult, MessagesNativeRequest,
};
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::skills::wiring::lookup::SkillLookup as _;
use betterlite_core::api::skills::wiring::messages::MessagesDispatchService as _;
use betterlite_core::routes::CallType;
use betterlite_core::skills::store::SkillPage;
use betterlite_core::skills::store::repository::{SkillRepository as _, SkillWrite};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;
use pyo3::Python;
use secrecy::SecretString;

use crate::app::spend::cli_writer_store;
use crate::guardrails::callback_caps::traits::{PreCallReturn, ProxyCallback as _};
use crate::routes::tests::{empty_config, state_for};

use super::lookup::SkillsLookup;
use super::messages::{MessagesDispatchAdapter, MessagesDispatchAdapterError, request_map};
use super::repository::OwnedSkillRepository;
use super::skills_hook;

const MESSAGE: &str = r#"{"id":"msg_1","type":"message","role":"assistant","model":"claude-3-haiku-20240307","content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":2,"output_tokens":1}}"#;

const STREAM: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-3-haiku-20240307\",\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":2,\"output_tokens\":0}}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

fn load(yaml: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap()
}

fn object(value: &str) -> JsonMap {
    serde_json::from_str(value).unwrap()
}

fn principal() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

fn no_database_config() -> Config {
    let mut config = empty_config();
    config.sections.database_urls.config_url = Some(SecretString::from("not a database url"));
    config
}

fn anthropic_config(api_base: &str) -> Config {
    load(&format!(
        "model_list:\n  - model_name: messages-test\n    litellm_params:\n      model: anthropic/claude-3-haiku-20240307\n      api_base: {api_base}\n      api_key: sk-upstream\n"
    ))
}

fn dispatch_input(api_base: &str, stream: bool) -> MessagesDispatchInput {
    let messages = vec![Json::Object(IndexMap::from([
        (String::from("role"), Json::Text(String::from("user"))),
        (String::from("content"), Json::Text(String::from("hello"))),
    ]))];
    MessagesDispatchInput {
        request: Some(MessagesNativeRequest {
            model: String::from("anthropic/claude-3-haiku-20240307"),
            messages,
            max_tokens: Some(16_i64),
            metadata: None,
            stop_sequences: None,
            stream,
            system: None,
            temperature: None,
            thinking: None,
            tool_choice: None,
            tools: None,
            top_k: None,
            top_p: None,
            container: None,
            api_base: Some(api_base.to_owned()),
            custom_llm_provider: None,
            presanitized: false,
            api_key: Some(SecretString::from("sk-upstream")),
            client: None,
        }),
        settings: CallSettings::default(),
        forwarded: IndexMap::new(),
    }
}

#[test]
fn skills_building_the_hook_starts_no_python() {
    let state = state_for(&no_database_config());
    assert!(Python::try_attach(|_| ()).is_none());
    let hook = skills_hook(&state);
    assert_eq!(hook.class_name(), "SkillsInjectionHook");
    assert!(Python::try_attach(|_| ()).is_none());
}

#[tokio::test]
async fn skills_owned_repository_without_database_answers_no_db_connected() {
    let repository = OwnedSkillRepository::new(None);
    assert!(matches!(
        repository.availability().unwrap_err(),
        TableError::Database(DbError::NoDbConnected)
    ));
    assert!(matches!(
        repository
            .find_unique("litellm_skill_missing")
            .await
            .unwrap_err(),
        TableError::Database(DbError::NoDbConnected)
    ));
    assert!(matches!(
        repository
            .find_many(SkillPage::default(), None)
            .await
            .unwrap_err(),
        TableError::Database(DbError::NoDbConnected)
    ));
}

#[tokio::test]
async fn skills_owned_repository_without_database_refuses_writes() {
    let repository = OwnedSkillRepository::new(None);
    let write = SkillWrite {
        skill_id: String::from("litellm_skill_missing"),
        display_title: None,
        description: None,
        instructions: None,
        source: String::from("test"),
        metadata: None,
        file_content: None,
        file_name: None,
        file_type: None,
        created_by: String::from("user"),
        updated_by: String::from("user"),
    };
    assert!(matches!(
        repository.create(write).await.unwrap_err(),
        TableError::Database(DbError::NoDbConnected)
    ));
    assert!(matches!(
        repository
            .delete("litellm_skill_missing")
            .await
            .unwrap_err(),
        TableError::Database(DbError::NoDbConnected)
    ));
}

#[tokio::test]
async fn skills_lookup_without_database_finds_no_skill() {
    let lookup = SkillsLookup::new(None);
    let found = lookup
        .fetch_skill("litellm_skill_missing", &principal())
        .await
        .unwrap();
    assert_eq!(found, None);
}

#[tokio::test]
async fn skills_chat_request_without_database_answers_missing_store() {
    let state = state_for(&no_database_config());
    assert!(cli_writer_store(&state).is_none());
    let hook = skills_hook(&state);
    let mut data = object(
        r#"{"model":"gpt-4o-mini","messages":[{"role":"user","content":"hi"}],"container":{"skills":[{"skill_id":"litellm_skill_missing"}]}}"#,
    );
    let before = data.clone();
    let outcome = hook
        .pre_call(&principal(), &mut data, CallType::Completion)
        .await
        .unwrap();
    assert_eq!(outcome, PreCallReturn::Unchanged);
    assert_eq!(data, before);
}

#[tokio::test]
async fn skills_chat_request_without_skills_passes_unchanged() {
    let state = state_for(&no_database_config());
    let hook = skills_hook(&state);
    let mut data = object(r#"{"model":"gpt-4o-mini","messages":[{"role":"user","content":"hi"}]}"#);
    let before = data.clone();
    let outcome = hook
        .pre_call(&principal(), &mut data, CallType::Completion)
        .await
        .unwrap();
    assert_eq!(outcome, PreCallReturn::Unchanged);
    assert_eq!(data, before);
}

#[tokio::test]
async fn skills_dispatch_turns_non_streaming_reply_into_response() {
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], MESSAGE),
        Duration::ZERO,
    )
    .unwrap();
    let api_base = format!("http://{}", upstream.address);
    let state = state_for(&anthropic_config(&api_base));
    let adapter = MessagesDispatchAdapter::new(&state);
    let result = adapter
        .dispatch(dispatch_input(&api_base, false))
        .await
        .unwrap();
    let MessagesNativeCallResult::Native(entry) = result else {
        panic!("the dispatch adapter did not answer a native result");
    };
    let MessagesEntryResult::Response(answer) = *entry else {
        panic!("the dispatch adapter did not answer a response");
    };
    let rendered = serde_json::to_value(answer).unwrap();
    assert_eq!(
        rendered.get("id").and_then(|value| value.as_str()),
        Some("msg_1")
    );
    assert_eq!(
        rendered.get("type").and_then(|value| value.as_str()),
        Some("message")
    );
    assert_eq!(
        rendered
            .pointer("/content/0/text")
            .and_then(|value| value.as_str()),
        Some("hello")
    );
    let request = upstream.finish().unwrap();
    assert!(request.line.starts_with("POST /v1/messages "));
    assert!(request.body.contains("\"max_tokens\":16"));
}

#[tokio::test]
async fn skills_dispatch_refuses_streaming_reply() {
    let upstream = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], STREAM),
        Duration::ZERO,
    )
    .unwrap();
    let api_base = format!("http://{}", upstream.address);
    let state = state_for(&anthropic_config(&api_base));
    let adapter = MessagesDispatchAdapter::new(&state);
    let result = adapter.dispatch(dispatch_input(&api_base, true)).await;
    let Err(error) = result else {
        panic!("the dispatch adapter accepted a streaming reply");
    };
    assert_eq!(error.to_string(), "the messages continuation cannot stream");
    assert!(matches!(error, MessagesDispatchAdapterError::Stream));
    let request = upstream.finish().unwrap();
    assert!(request.line.starts_with("POST /v1/messages "));
}

#[test]
fn skills_request_map_carries_typed_request_fields() {
    let input: MessagesDispatchInput = serde_json::from_str(
        r#"{"request":{"model":"m","messages":[{"role":"user","content":"hello"}],"max_tokens":16,"metadata":{"user_id":"u1"},"stop_sequences":["stop"],"stream":true,"system":"sys","temperature":0.25,"thinking":{"type":"enabled"},"tool_choice":"auto","tools":[{"name":"tool"}],"top_k":7,"top_p":0.8,"container":{"skills":[]},"api_base":"http://127.0.0.1:1","custom_llm_provider":"anthropic","presanitized":true},"forwarded":{}}"#,
    )
    .unwrap();
    let mapped = request_map(&input).unwrap();
    let expected: JsonValue = serde_json::from_str(
        r#"{"model":"m","messages":[{"role":"user","content":"hello"}],"max_tokens":16,"metadata":{"user_id":"u1"},"stop_sequences":["stop"],"stream":true,"system":"sys","temperature":0.25,"thinking":{"type":"enabled"},"tool_choice":"auto","tools":[{"name":"tool"}],"top_k":7,"top_p":0.8,"container":{"skills":[]},"api_base":"http://127.0.0.1:1","custom_llm_provider":"anthropic"}"#,
    )
    .unwrap();
    assert_eq!(JsonValue::Object(mapped), expected);
}

#[test]
fn skills_request_map_sets_api_key_and_replaces_forwarded_fields() {
    let mut input = dispatch_input("http://127.0.0.1:1", false);
    input
        .forwarded
        .insert(String::from("model"), Json::Text(String::from("wrong")));
    input
        .forwarded
        .insert(String::from("extra"), Json::Bool(true));
    let mapped = request_map(&input).unwrap();
    assert_eq!(
        mapped.get("model"),
        Some(&JsonValue::String(String::from(
            "anthropic/claude-3-haiku-20240307"
        )))
    );
    assert_eq!(
        mapped.get("api_key"),
        Some(&JsonValue::String(String::from("sk-upstream")))
    );
    assert_eq!(mapped.get("extra"), Some(&JsonValue::Bool(true)));
}

#[tokio::test]
async fn skills_dispatch_refuses_input_without_request() {
    let state = state_for(&no_database_config());
    let adapter = MessagesDispatchAdapter::new(&state);
    let input = MessagesDispatchInput {
        request: None,
        settings: CallSettings::default(),
        forwarded: IndexMap::new(),
    };
    let result = adapter.dispatch(input).await;
    let Err(error) = result else {
        panic!("the dispatch adapter accepted an input without a request");
    };
    assert_eq!(error.to_string(), "the messages input carries no request");
    assert!(matches!(
        error,
        MessagesDispatchAdapterError::MissingRequest
    ));
}

#[tokio::test]
async fn skills_dispatch_propagates_gateway_failure() {
    let body = r#"{"type":"error","error":{"type":"api_error","message":"upstream exploded"}}"#;
    let upstream = serve(
        reply(
            "500 Internal Server Error",
            &[("content-type", "application/json")],
            body,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let api_base = format!("http://{}", upstream.address);
    let state = state_for(&anthropic_config(&api_base));
    let adapter = MessagesDispatchAdapter::new(&state);
    let result = adapter.dispatch(dispatch_input(&api_base, false)).await;
    let Err(error) = result else {
        panic!("the dispatch adapter accepted a failed reply");
    };
    assert!(matches!(error, MessagesDispatchAdapterError::Gateway(_)));
    let request = upstream.finish().unwrap();
    assert!(request.line.starts_with("POST /v1/messages "));
}
