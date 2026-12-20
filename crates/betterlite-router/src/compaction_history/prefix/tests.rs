#![cfg(test)]

use std::fmt::Debug;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_input_messages::error::InputMessagesError;
use betterlite_core::api::responses_tool_namespaces::error::NamespaceToolsError;
use betterlite_core::api::responses_tool_namespaces::records::{
    CacheWrite, FunctionRecord, ToolCallRecord,
};
use betterlite_core::api::responses_tool_results::tool_output::store_tool_calls;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::{ChatMessage, MessageContent, Role, Tool};
use tracing::field::{Field, Visit};
use tracing::subscriber::with_default;
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};

use crate::compaction_history::compactor::{ParentInput, ResponsesInput, compactor_input};
use crate::compaction_history::contracts::{History, ResponsesPayload, SummaryTools};
use crate::compaction_history::error::{CompactionSource, ErrorKind};
use crate::compaction_history::prefix::CachedPrefix;

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<String>>>);

#[derive(Default)]
struct Message(String);

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl<Inner: Subscriber> Layer<Inner> for Logs {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, Inner>) {
        if *event.metadata().level() != Level::WARN {
            return;
        }
        let mut message = Message::default();
        event.record(&mut message);
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(message.0);
    }
}

fn cache_with_cached_call(call_id: &str) -> DualLocalCache {
    let cache = DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).unwrap();
    store_tool_calls(
        &cache,
        vec![CacheWrite {
            key: call_id.to_owned(),
            value: ToolCallRecord {
                id: call_id.to_owned(),
                kind: "function".to_owned(),
                function: FunctionRecord {
                    name: "lookup".to_owned(),
                    arguments: Json::Text("{}".to_owned()),
                    status: None,
                    provider_specific_fields: None,
                },
                provider_specific_fields: None,
            },
        }],
    );
    cache
}

fn closed_history(call_id: &str) -> History {
    History {
        instruction_count: 0,
        prefix_count: 1,
        tail_count: 1,
        calls: vec![call_id.to_owned()],
        results: vec![call_id.to_owned()],
    }
}

#[test]
fn prefix_reads_the_cached_call() {
    let prefix = CachedPrefix {
        cache: Arc::new(cache_with_cached_call("call_cached")),
        limits: ApiLimits::default(),
    };
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"type":"function_call_output","call_id":"call_cached","output":"42"}]"#,
    )
    .unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    let messages = prefix.messages(&items, &request).unwrap();
    assert_eq!(messages[0].role, Role::Assistant);
    assert_eq!(messages[1].role, Role::Tool);
    assert_eq!(
        messages[1].content,
        Some(MessageContent::Text("42".to_owned()))
    );
    let expected: Vec<ChatMessage> = serde_json::from_str(
        r#"[{"role":"assistant","tool_calls":[{"id":"call_cached","type":"function","function":{"name":"lookup","arguments":"{}"},"index":0}]},{"role":"tool","content":"42","tool_call_id":"call_cached"}]"#,
    )
    .unwrap();
    assert_eq!(messages, expected);
}

#[test]
fn prefix_puts_instructions_first() {
    let cache = DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).unwrap();
    let prefix = CachedPrefix {
        cache: Arc::new(cache),
        limits: ApiLimits::default(),
    };
    let items: Vec<Json> =
        serde_json::from_str(r#"[{"type":"message","role":"user","content":"hi"}]"#).unwrap();
    let request: Json = serde_json::from_str(r#"{"instructions":"Follow the guide."}"#).unwrap();
    let messages = prefix.messages(&items, &request).unwrap();
    assert_eq!(messages[0].role, Role::System);
    assert_eq!(
        messages[0].content,
        Some(MessageContent::Text("Follow the guide.".to_owned()))
    );
    let expected: Vec<ChatMessage> = serde_json::from_str(
        r#"[{"role":"system","content":"Follow the guide."},{"role":"user","content":"hi"}]"#,
    )
    .unwrap();
    assert_eq!(messages, expected);
}

#[test]
fn prefix_ignores_empty_and_non_text_instructions() {
    let cache = DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).unwrap();
    let prefix = CachedPrefix {
        cache: Arc::new(cache),
        limits: ApiLimits::default(),
    };
    let items: Vec<Json> =
        serde_json::from_str(r#"[{"type":"message","role":"user","content":"hi"}]"#).unwrap();
    let expected: Vec<ChatMessage> =
        serde_json::from_str(r#"[{"role":"user","content":"hi"}]"#).unwrap();
    let empty: Json = serde_json::from_str(r#"{"instructions":""}"#).unwrap();
    assert_eq!(prefix.messages(&items, &empty).unwrap(), expected);
    let numeric: Json = serde_json::from_str(r#"{"instructions":7}"#).unwrap();
    assert_eq!(prefix.messages(&items, &numeric).unwrap(), expected);
    let absent: Json = serde_json::from_str("{}").unwrap();
    assert_eq!(prefix.messages(&items, &absent).unwrap(), expected);
    let non_object: Json = serde_json::from_str("[]").unwrap();
    assert_eq!(prefix.messages(&items, &non_object).unwrap(), expected);
}

#[test]
fn prefix_flattens_namespace_tools() {
    let cache = DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).unwrap();
    let prefix = CachedPrefix {
        cache: Arc::new(cache),
        limits: ApiLimits::default(),
    };
    let tools: Vec<Json> = serde_json::from_str(
        r#"[
            {"type":"namespace","name":"crm","description":"CRM tools","tools":[
                {"type":"function","name":"lookup","description":"Find a contact",
                 "parameters":{"properties":{"id":{"type":"string"}}}},
                {"type":"function","name":"create"}
            ]},
            {"type":"web_search","search_context_size":"high"}
        ]"#,
    )
    .unwrap();
    let converted = prefix.tools(&tools).unwrap();
    let expected: Vec<Tool> = serde_json::from_str(
        r#"[
            {"type":"function","function":{"name":"crm__lookup","description":"CRM tools\n\nFind a contact",
             "parameters":{"type":"object","properties":{"id":{"type":"string"}}},"strict":false}},
            {"type":"function","function":{"name":"crm__create","description":"CRM tools",
             "parameters":{"type":"object"},"strict":false}}
        ]"#,
    )
    .unwrap();
    assert_eq!(converted.len(), 2);
    assert_eq!(converted, expected);
}

#[test]
fn prefix_warns_for_an_unsupported_builtin() {
    let cache = DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).unwrap();
    let prefix = CachedPrefix {
        cache: Arc::new(cache),
        limits: ApiLimits::default(),
    };
    let tools: Vec<Json> = serde_json::from_str(
        r#"[{"type":"shell"},{"type":"local_shell"},{"type":"function","name":"kept"}]"#,
    )
    .unwrap();
    let logs = Logs::default();
    let subscriber = tracing_subscriber::registry().with(logs.clone());
    let converted = with_default(subscriber, || prefix.tools(&tools).unwrap());
    assert_eq!(converted.len(), 1);
    assert_eq!(converted[0].kind.as_str(), "function");
    let warnings = logs
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(
        warnings,
        vec![
            "Dropping Responses API tool of type 'shell': it has no Chat Completions equivalent and the target provider would reject the request."
                .to_owned(),
            "Dropping Responses API tool of type 'local_shell': it has no Chat Completions equivalent and the target provider would reject the request."
                .to_owned()
        ]
    );
}

#[test]
fn prefix_keeps_reasoning_as_inspection_text() {
    let cache = DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).unwrap();
    let prefix = CachedPrefix {
        cache: Arc::new(cache),
        limits: ApiLimits::default(),
    };
    let items: Vec<Json> =
        serde_json::from_str(r#"[{"type":"reasoning","content":"thought"}]"#).unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    let messages = prefix.messages(&items, &request).unwrap();
    let expected: Vec<ChatMessage> =
        serde_json::from_str(r#"[{"role":"user","content":"thought"}]"#).unwrap();
    assert_eq!(messages, expected);
}

#[test]
fn prefix_conflict_is_a_conversion_error() {
    let cache = DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).unwrap();
    let prefix = CachedPrefix {
        cache: Arc::new(cache),
        limits: ApiLimits::default(),
    };
    let tools: Vec<Json> = serde_json::from_str(
        r#"[
            {"type":"namespace","name":"crm","tools":[{"type":"function","name":"lookup"}]},
            {"type":"function","name":"crm__lookup"}
        ]"#,
    )
    .unwrap();
    let error = prefix.tools(&tools).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion);
    assert!(error.model.is_empty());
    assert_eq!(
        error.reason,
        "Top-level function names conflict with flattened namespace tools: crm__lookup"
    );
    assert!(matches!(
        error.source,
        Some(CompactionSource::Tools(NamespaceToolsError::Conflict { names }))
            if names == "crm__lookup"
    ));
}

#[test]
fn prefix_input_failure_keeps_the_input_source() {
    let cache = DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).unwrap();
    let prefix = CachedPrefix {
        cache: Arc::new(cache),
        limits: ApiLimits::default(),
    };
    let items: Vec<Json> = serde_json::from_str("[7]").unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    let error = prefix.messages(&items, &request).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion);
    assert!(error.model.is_empty());
    assert_eq!(error.reason, "input item 0 is not a JSON object");
    assert!(matches!(
        error.source,
        Some(CompactionSource::Input(InputMessagesError::ItemNotObject {
            position: 0
        }))
    ));
}

#[test]
fn prefix_unreadable_message_is_a_conversion_error() {
    let cache = DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).unwrap();
    let prefix = CachedPrefix {
        cache: Arc::new(cache),
        limits: ApiLimits::default(),
    };
    let items: Vec<Json> = serde_json::from_str(r#"[{"role":"wizard","content":"hi"}]"#).unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    let error = prefix.messages(&items, &request).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion);
    assert!(matches!(error.source, Some(CompactionSource::Json(_))));
}

#[test]
fn prefix_unreadable_tool_is_a_conversion_error() {
    let cache = DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).unwrap();
    let prefix = CachedPrefix {
        cache: Arc::new(cache),
        limits: ApiLimits::default(),
    };
    let tools: Vec<Json> = serde_json::from_str(r#"[{"type":"mcp","function":5}]"#).unwrap();
    let error = prefix.tools(&tools).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion);
    assert!(matches!(error.source, Some(CompactionSource::Json(_))));
}

#[test]
fn compactor_input_reads_the_cache() {
    let prefix = CachedPrefix {
        cache: Arc::new(cache_with_cached_call("call_cached")),
        limits: ApiLimits::default(),
    };
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"type":"function_call_output","call_id":"call_cached","output":"42"},{"type":"message","role":"user","content":"latest"}]"#,
    )
    .unwrap();
    let tools: Vec<Json> = serde_json::from_str("[]").unwrap();
    let request: Json = serde_json::from_str(r#"{"model":"parent-model"}"#).unwrap();
    let payload = ResponsesPayload {
        model: "parent-model",
        items: &items,
        tools: &tools,
        request: &request,
        system: None,
        user: None,
    };
    let history = closed_history("call_cached");
    let parent = ParentInput::Responses(&ResponsesInput {
        payload: &payload,
        converter: &prefix,
    });
    let summary = compactor_input(&parent, &history, 512).unwrap();
    assert_eq!(summary.model, "parent-model");
    assert_eq!(summary.max_tokens, 512);
    assert_eq!(summary.tools, Some(SummaryTools::Chat(Vec::new())));
    assert_eq!(summary.messages[0].role, Role::Assistant);
    let expected: Vec<ChatMessage> = serde_json::from_str(
        r#"[{"role":"assistant","tool_calls":[{"id":"call_cached","type":"function","function":{"name":"lookup","arguments":"{}"},"index":0}]},{"role":"tool","content":"42","tool_call_id":"call_cached"}]"#,
    )
    .unwrap();
    assert_eq!(summary.messages, expected);
}
