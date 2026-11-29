use indexmap::IndexMap;
use serde_json::Number;

use betterlite_models::decisions::Json;

use crate::api::messages_chat_call::error::MessagesChatCallError;
use crate::api::messages_chat_output::output::{
    AnthropicStopReason, ContentBlock, ContentEntry, ContextManagement,
};
use crate::api::messages_chat_prepare::prepare::{DispatchFailure, PrepareError};
use crate::api::messages_chat_tools_schema::tools::ToolNameMapping;
use crate::api::messages_chat_transform::settings::AdapterSettings;
use crate::api::messages_context_clear::error::ContextManagementError;
use crate::api::messages_context_clear::result::{
    AppliedEdit, PolyfillResult, UsageIteration, UsageKind,
};

use super::{
    Completion, Declared, Echo, HELLO, NoBridge, Quiet, RecordingDispatch, Router,
    TRANSLATED_MODEL, base_deps, json_value, messages_call, numbers, object, policies, principal,
    responses, run_async, run_sync, translated,
};

fn clear_spec() -> Json {
    json_value(r#"{"edits":[{"type":"clear_tool_uses_20250919"}]}"#)
}

fn summary(messages: &str, system: Option<&str>) -> PolyfillResult {
    PolyfillResult {
        messages: match json_value(messages) {
            Json::List(items) => items,
            Json::Bool(_) | Json::Null | Json::Number(_) | Json::Text(_) | Json::Object(_) => {
                panic!("the polyfill messages are a list")
            }
        },
        system: system.map(|text| Json::Text(text.to_owned())),
        applied_edits: Vec::new(),
        compaction_block: None,
        iterations_usage: None,
    }
}

#[tokio::test]
async fn messages_chat_http() {
    let messages = vec![json_value(r#"{"role":"user","content":"Hi"}"#)];
    let mut extras = IndexMap::new();
    extras.insert(
        "output_config".to_owned(),
        json_value(r#"{"format":{"type":"json_schema"}}"#),
    );
    extras.insert("safeguards".to_owned(), json_value("{}"));
    extras.insert("anthropic_messages".to_owned(), Json::Bool(true));
    let completion = Completion::answering(HELLO);
    let dispatcher = RecordingDispatch::new(None);
    let quiet = Quiet::new();
    let bridge = NoBridge;
    let declared = Declared;
    let settings = AdapterSettings::new(&declared);
    let deps = base_deps(
        policies(settings, &quiet, &bridge),
        &dispatcher,
        None,
        &completion,
    );
    let mut message_call = messages_call(&messages, extras.clone(), None);
    let outcome = run_async(&mut message_call, &deps, &translated())
        .await
        .expect("the async call answers");
    let message = responses(&outcome);
    assert_eq!(message.model, TRANSLATED_MODEL);
    assert_eq!(message.stop_reason, AnthropicStopReason::EndTurn);
    assert_eq!(message.usage.input_tokens, 5);
    assert_eq!(message.usage.output_tokens, 2);
    match message.content.first().expect("the message carries text") {
        ContentEntry::Block(ContentBlock::Text { text }) => assert_eq!(text, "Hello"),
        ContentEntry::Block(other) => panic!("expected a text block, got {other:?}"),
        ContentEntry::Compaction(_) => panic!("the answer carries no compaction block"),
    }
    assert_eq!(completion.calls(), 1);
    assert_eq!(
        completion.field(0, "model"),
        Some(Json::Text(TRANSLATED_MODEL.to_owned()))
    );
    assert_eq!(
        completion.field(0, "max_tokens"),
        Some(Json::Number(Number::from(32_i64)))
    );
    assert_eq!(
        completion.field(0, "temperature"),
        Some(Json::Number(numbers()))
    );
    assert_eq!(
        completion.field(0, "messages"),
        Some(json_value(r#"[{"role":"user","content":"Hi"}]"#))
    );
    assert_eq!(completion.field(0, "output_config"), None);
    assert_eq!(completion.field(0, "safeguards"), None);
    assert_eq!(completion.field(0, "anthropic_messages"), None);

    let completion = Completion::answering(HELLO);
    let dispatcher = RecordingDispatch::new(None);
    let deps = base_deps(
        policies(settings, &quiet, &bridge),
        &dispatcher,
        None,
        &completion,
    );
    let mut message_call = messages_call(&messages, extras, None);
    let outcome = run_sync(&mut message_call, &deps, &translated())
        .await
        .expect("the sync call answers");
    assert_eq!(responses(&outcome).usage.input_tokens, 5);
    assert_eq!(completion.calls(), 1);
    assert_eq!(
        completion.field(0, "temperature"),
        Some(Json::Number(numbers()))
    );
}

#[tokio::test]
async fn sync_async_context_routing() {
    let messages = vec![json_value(r#"{"role":"user","content":"Hi"}"#)];
    let proxy = Router;
    let explicit = Router;
    let quiet = Quiet::new();
    let bridge = NoBridge;
    let declared = Declared;
    let settings = AdapterSettings::new(&declared);
    let spec = clear_spec();

    let completion = Completion::answering(HELLO);
    let dispatcher = RecordingDispatch::new(Some(&proxy));
    let deps = base_deps(
        policies(settings, &quiet, &bridge),
        &dispatcher,
        Some(&proxy),
        &completion,
    );
    let mut message_call = messages_call(&messages, IndexMap::new(), Some(&spec));
    run_async(&mut message_call, &deps, &translated())
        .await
        .expect("the async call answers");
    assert_eq!(
        dispatcher
            .recorded()
            .first()
            .expect("the dispatch ran")
            .router,
        "proxy"
    );

    let completion = Completion::answering(HELLO);
    let dispatcher = RecordingDispatch::new(Some(&proxy)).explicit(&explicit);
    let deps = base_deps(
        policies(settings, &quiet, &bridge),
        &dispatcher,
        Some(&proxy),
        &completion,
    );
    let mut message_call = messages_call(&messages, IndexMap::new(), Some(&spec));
    message_call.router = Some(&explicit);
    run_async(&mut message_call, &deps, &translated())
        .await
        .expect("the async call answers");
    assert_eq!(
        dispatcher
            .recorded()
            .first()
            .expect("the dispatch ran")
            .router,
        "explicit"
    );

    let completion = Completion::answering(HELLO);
    let dispatcher = RecordingDispatch::new(Some(&proxy)).explicit(&explicit);
    let deps = base_deps(
        policies(settings, &quiet, &bridge),
        &dispatcher,
        Some(&proxy),
        &completion,
    );
    let mut message_call = messages_call(&messages, IndexMap::new(), Some(&spec));
    message_call.router = Some(&explicit);
    run_sync(&mut message_call, &deps, &translated())
        .await
        .expect("the sync call answers");
    assert_eq!(
        dispatcher
            .recorded()
            .first()
            .expect("the dispatch ran")
            .router,
        "explicit"
    );

    let completion = Completion::answering(HELLO);
    let dispatcher = RecordingDispatch::new(Some(&proxy));
    let deps = base_deps(
        policies(settings, &quiet, &bridge),
        &dispatcher,
        Some(&proxy),
        &completion,
    );
    let mut message_call = messages_call(&messages, IndexMap::new(), Some(&spec));
    run_sync(&mut message_call, &deps, &translated())
        .await
        .expect("the sync call answers");
    assert_eq!(
        dispatcher
            .recorded()
            .first()
            .expect("the dispatch ran")
            .router,
        "none"
    );

    let completion = Completion::answering(HELLO);
    let dispatcher = RecordingDispatch::new(Some(&proxy));
    let deps = base_deps(
        policies(settings, &quiet, &bridge),
        &dispatcher,
        Some(&proxy),
        &completion,
    );
    let mut message_call = messages_call(&messages, IndexMap::new(), None);
    run_sync(&mut message_call, &deps, &translated())
        .await
        .expect("the sync call answers");
    assert!(dispatcher.recorded().is_empty());

    let completion = Completion::answering(HELLO);
    let dispatcher = RecordingDispatch::new(Some(&proxy)).answering(summary(
        r#"[{"role":"user","content":"cleared"}]"#,
        Some("summary system"),
    ));
    let deps = base_deps(
        policies(settings, &quiet, &bridge),
        &dispatcher,
        Some(&proxy),
        &completion,
    );
    let mut metadata = IndexMap::new();
    metadata.insert(
        "litellm_metadata".to_owned(),
        json_value(r#"{"user_api_key":"k","user_api_key_auth":{"api_key":"k"}}"#),
    );
    let key = principal(r#"{"api_key":"k"}"#);
    let mut message_call = messages_call(&messages, metadata, Some(&spec));
    message_call.principal = Some(&key);
    run_sync(&mut message_call, &deps, &Echo::new())
        .await
        .expect("the sync call answers");
    let seen = dispatcher.recorded().pop().expect("the dispatch ran");
    assert_eq!(
        seen.messages,
        vec![json_value(r#"{"role":"user","content":"Hi"}"#)]
    );
    assert_eq!(seen.system, None);
    let forwarded = seen.metadata.expect("the proxy metadata is forwarded");
    assert_eq!(
        forwarded.get("user_api_key"),
        Some(&Json::Text("k".to_owned()))
    );
    assert!(seen.principal);
    assert_eq!(
        completion.field(0, "messages"),
        Some(json_value(r#"[{"role":"user","content":"cleared"}]"#))
    );
    assert_eq!(
        completion.field(0, "system"),
        Some(Json::Text("summary system".to_owned()))
    );

    let completion = Completion::answering(HELLO);
    let dispatcher = RecordingDispatch::new(Some(&proxy));
    let deps = base_deps(
        policies(settings, &quiet, &bridge),
        &dispatcher,
        Some(&proxy),
        &completion,
    );
    let compacting = vec![
        json_value(
            r#"{"role":"assistant","content":[{"type":"compaction","content":"summary text"}]}"#,
        ),
        json_value(r#"{"role":"user","content":[{"type":"text","text":"q"}]}"#),
    ];
    let mut message_call = messages_call(&compacting, IndexMap::new(), None);
    run_sync(&mut message_call, &deps, &Echo::new())
        .await
        .expect("the compaction call answers");
    assert!(dispatcher.recorded().is_empty());
    assert_eq!(
        completion.field(0, "messages"),
        Some(json_value(
            r#"[{"role":"user","content":[{"type":"text","text":"q"}]}]"#
        ))
    );
    assert_eq!(
        completion.field(0, "system"),
        Some(json_value(
            r#""Previous conversation summary: summary text""#
        ))
    );
}

#[tokio::test]
async fn restored_tools_and_polyfill() {
    let messages = vec![json_value(r#"{"role":"user","content":"look it up"}"#)];
    let truncated = "lookup_truncated";
    let original = "lookup_original";
    let mut mapping = ToolNameMapping::new();
    mapping.insert(truncated.to_owned(), original.to_owned());
    let translation = Echo::scripted_with_mapping(
        object(
            r#"{"model":"gpt-4o-mini","messages":[{"role":"user","content":"look it up"}],"max_tokens":32}"#,
        ),
        mapping,
    );
    let record = format!(
        r#"{{"id":"chat_b","model":"gpt-4o-mini","choices":[{{"message":{{"content":null,"tool_calls":[{{"id":"toolu_1","function":{{"name":"{truncated}","arguments":"{{\"q\":1}}"}}}}]}},"finish_reason":"tool_calls"}}],"usage":{{"prompt_tokens":7,"completion_tokens":3}}}}"#
    );
    let edit = AppliedEdit {
        edit_type: Some("clear_tool_uses_20250919".to_owned()),
        cleared_input_tokens: None,
        cleared_tool_uses: Some(1),
        cleared_thinking_turns: None,
        summary_input_tokens: None,
        summary_output_tokens: None,
        error: None,
        warnings: None,
    };
    let completion = Completion::answering(&record);
    let dispatcher = RecordingDispatch::new(None).answering(PolyfillResult {
        messages: messages.clone(),
        system: None,
        applied_edits: vec![edit.clone()],
        compaction_block: None,
        iterations_usage: Some(vec![UsageIteration {
            kind: UsageKind::Compaction,
            input_tokens: Some(4),
            output_tokens: Some(1),
        }]),
    });
    let quiet = Quiet::new();
    let bridge = NoBridge;
    let declared = Declared;
    let settings = AdapterSettings::new(&declared);
    let deps = base_deps(
        policies(settings, &quiet, &bridge),
        &dispatcher,
        None,
        &completion,
    );
    let spec = clear_spec();
    let mut message_call = messages_call(&messages, IndexMap::new(), Some(&spec));
    let outcome = run_async(&mut message_call, &deps, &translation)
        .await
        .expect("the call answers");
    let message = responses(&outcome);
    match message
        .content
        .first()
        .expect("the message carries the tool call")
    {
        ContentEntry::Block(ContentBlock::ToolUse { name, .. }) => assert_eq!(name, original),
        ContentEntry::Block(
            ContentBlock::Text { .. }
            | ContentBlock::Thinking { .. }
            | ContentBlock::RedactedThinking { .. },
        ) => panic!("expected a tool use block"),
        ContentEntry::Compaction(_) => panic!("the answer carries no compaction block"),
    }
    assert_eq!(
        message.context_management,
        Some(ContextManagement {
            applied_edits: vec![edit],
        })
    );
    assert_eq!(
        message
            .usage
            .iterations
            .as_ref()
            .and_then(|iterations| iterations.first())
            .map(|iteration| (iteration.input_tokens, iteration.output_tokens)),
        Some((Some(4), Some(1)))
    );

    let completion = Completion::answering(HELLO);
    let dispatcher =
        RecordingDispatch::new(None).failing(DispatchFailure::Context(ContextManagementError {
            status_code: 429,
            message: "too many tokens".to_owned(),
        }));
    let deps = base_deps(
        policies(settings, &quiet, &bridge),
        &dispatcher,
        None,
        &completion,
    );
    let mut message_call = messages_call(&messages, IndexMap::new(), Some(&spec));
    let failure = run_async(&mut message_call, &deps, &translated())
        .await
        .err()
        .expect("the context error stops the call");
    match failure {
        MessagesChatCallError::Preparation(PrepareError::Context(error)) => {
            assert_eq!(error.status_code, 429);
            assert_eq!(error.message, "too many tokens");
        }
        MessagesChatCallError::Arguments(_)
        | MessagesChatCallError::Preparation(PrepareError::History(_) | PrepareError::Shape(_))
        | MessagesChatCallError::Completion(_)
        | MessagesChatCallError::Output(_)
        | MessagesChatCallError::StreamTranslation
        | MessagesChatCallError::ResponseTranslation => panic!("expected the context error"),
    }
    assert_eq!(completion.calls(), 0);
}

#[tokio::test]
async fn chat_provider_failure() {
    let messages = vec![json_value(r#"{"role":"user","content":"Hi"}"#)];
    let completion = Completion::failing();
    let dispatcher = RecordingDispatch::new(None);
    let quiet = Quiet::new();
    let bridge = NoBridge;
    let declared = Declared;
    let settings = AdapterSettings::new(&declared);
    let deps = base_deps(
        policies(settings, &quiet, &bridge),
        &dispatcher,
        None,
        &completion,
    );
    let mut message_call = messages_call(&messages, IndexMap::new(), None);
    let failure = run_sync(&mut message_call, &deps, &translated())
        .await
        .err()
        .expect("the provider failure stops the call");
    match failure {
        MessagesChatCallError::Completion(error) => {
            assert_eq!(error.to_string(), "the provider refused");
        }
        MessagesChatCallError::Arguments(_)
        | MessagesChatCallError::Preparation(_)
        | MessagesChatCallError::Output(_)
        | MessagesChatCallError::StreamTranslation
        | MessagesChatCallError::ResponseTranslation => panic!("expected the provider failure"),
    }
    assert_eq!(completion.calls(), 1);
}
