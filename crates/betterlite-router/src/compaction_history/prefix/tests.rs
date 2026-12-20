#![cfg(test)]

use std::fmt::Debug;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::api_boundaries::{ApiLimitError, ApiLimits};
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

use crate::compaction_history::compactor::{
    ParentInput, ResponsesInput, ResponsesPrefix as _, compactor_input,
};
use crate::compaction_history::contracts::{History, ResponsesPayload, SummaryTools};
use crate::compaction_history::error::{CompactionSource, ErrorKind, RequestValidationError};
use crate::compaction_history::prefix::CachedPrefix;
use crate::compaction_history::prefix::validation::validate_input_items;

mod compaction_validation;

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

fn prefix_with_limits(limits: ApiLimits) -> CachedPrefix {
    let cache = DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).unwrap();
    CachedPrefix {
        cache: Arc::new(cache),
        limits,
    }
}

fn assert_conversion_invalid(input: &str, expected_kind: &str) {
    let prefix = prefix_with_limits(ApiLimits::default());
    let items: Vec<Json> = serde_json::from_str(input).unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    let error = prefix.messages(&items, &request).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion);
    assert!(
        error
            .reason
            .starts_with(&format!("input item 0 of type {expected_kind} is invalid"))
    );
    assert!(matches!(
        error.source,
        Some(CompactionSource::Validation(
            RequestValidationError::Invalid {
                position: 0,
                kind,
                ..
            }
        )) if kind.as_str() == expected_kind
    ));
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
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"thought"}]}]"#,
    )
    .unwrap();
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
    let items: Vec<Json> =
        serde_json::from_str(r#"[{"type":"message","role":"wizard","content":"hi"}]"#).unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    let error = prefix.messages(&items, &request).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion);
    assert!(matches!(
        error.source,
        Some(CompactionSource::Validation(
            RequestValidationError::Invalid {
                position: 0,
                kind,
                ..
            }
        )) if kind == "message"
    ));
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
fn prefix_direct_function_call_keeps_null_content() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let items: Vec<Json> = serde_json::from_str(
        r#"[
            {"type":"function_call","call_id":"call_direct","name":"lookup","arguments":"{}"},
            {"type":"function_call_output","call_id":"call_direct","output":"42"}
        ]"#,
    )
    .unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    let messages = prefix.messages(&items, &request).unwrap();
    let wire: Vec<Json> = serde_json::from_value(serde_json::to_value(&messages).unwrap()).unwrap();
    let expected: Vec<Json> = serde_json::from_str(
        r#"[
            {"role":"assistant","content":null,"tool_calls":[{"id":"call_direct","type":"function","function":{"name":"lookup","arguments":"{}"},"index":0}]},
            {"role":"tool","content":"42","tool_call_id":"call_direct"}
        ]"#,
    )
    .unwrap();
    assert_eq!(wire, expected);
}

#[test]
fn prefix_rejects_incomplete_function_call_output() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let items: Vec<Json> = serde_json::from_str(
        r#"[
            {"type":"function_call","call_id":"call_incomplete","name":"lookup","arguments":"{}"},
            {"type":"function_call_output","call_id":"call_incomplete"}
        ]"#,
    )
    .unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    let error = prefix.messages(&items, &request).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion);
    assert_eq!(error.model, "");
    assert!(
        error
            .reason
            .starts_with("input item 1 of type function_call_output is invalid")
    );
    assert!(matches!(
        error.source,
        Some(CompactionSource::Validation(
            RequestValidationError::Invalid {
                position: 1,
                kind,
                ..
            }
        )) if kind == "function_call_output"
    ));
}

#[test]
fn prefix_rejects_unknown_item_type() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let items: Vec<Json> =
        serde_json::from_str(r#"[{"type":"mystery","role":"user","content":"hi"}]"#).unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    let error = prefix.messages(&items, &request).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion);
    assert_eq!(error.reason, "input item 0 has unsupported type mystery");
    assert!(matches!(
        error.source,
        Some(CompactionSource::Validation(
            RequestValidationError::UnknownType { position: 0, kind }
        )) if kind == "mystery"
    ));
}

#[test]
fn prefix_rejects_non_text_item_type() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let items: Vec<Json> =
        serde_json::from_str(r#"[{"type":7,"role":"user","content":"hi"}]"#).unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    let error = prefix.messages(&items, &request).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion);
    assert_eq!(error.reason, "input item 0 must have a string type");
    assert!(matches!(
        error.source,
        Some(CompactionSource::Validation(
            RequestValidationError::TypeNotText { position: 0 }
        ))
    ));
}

#[test]
fn prefix_accepts_an_item_reference() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"id":"item_1"},{"id":"item_2","type":"item_reference"},{"id":"item_3","type":null}]"#,
    )
    .unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    assert!(prefix.messages(&items, &request).unwrap().is_empty());
}

#[test]
fn prefix_messages_limit_checks_before_validation_and_copy() {
    let prefix = prefix_with_limits(ApiLimits {
        max_json_bytes: 16 * 1024 * 1024,
        max_event_bytes: 1024 * 1024,
        max_items: 2,
    });
    let request: Json = serde_json::from_str("{}").unwrap();
    let at_limit: Vec<Json> =
        serde_json::from_str(r#"[{"role":"user","content":"a"},{"role":"user","content":"b"}]"#)
            .unwrap();
    assert_eq!(prefix.messages(&at_limit, &request).unwrap().len(), 2);
    let above_limit: Vec<Json> = serde_json::from_str(
        r#"[
            {"role":"user","content":"a"},
            {"role":"user","content":"b"},
            {"type":"function_call_output","call_id":"call_limit"}
        ]"#,
    )
    .unwrap();
    let error = prefix.messages(&above_limit, &request).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion);
    assert_eq!(
        error.reason,
        "the request collected 3 items; the maximum is 2"
    );
    assert!(matches!(
        error.source,
        Some(CompactionSource::Input(InputMessagesError::Limit(
            ApiLimitError::TooManyItems {
                observed: 3,
                limit: 2,
            }
        )))
    ));
}

#[test]
fn prefix_tools_limit_counts_ordinary_tools() {
    let prefix = prefix_with_limits(ApiLimits {
        max_json_bytes: 16 * 1024 * 1024,
        max_event_bytes: 1024 * 1024,
        max_items: 2,
    });
    let at_limit: Vec<Json> =
        serde_json::from_str(r#"[{"type":"function","name":"a"},{"type":"function","name":"b"}]"#)
            .unwrap();
    assert_eq!(prefix.tools(&at_limit).unwrap().len(), 2);
    let above_limit: Vec<Json> = serde_json::from_str(
        r#"[
            {"type":"function","name":"a"},
            {"type":"function","name":"b"},
            {"type":"function","name":"c"}
        ]"#,
    )
    .unwrap();
    let error = prefix.tools(&above_limit).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion);
    assert_eq!(
        error.reason,
        "the request collected 3 items; the maximum is 2"
    );
    assert!(matches!(
        error.source,
        Some(CompactionSource::Limit(ApiLimitError::TooManyItems {
            observed: 3,
            limit: 2,
        }))
    ));
}

#[test]
fn prefix_tools_limit_counts_namespace_members() {
    let prefix = prefix_with_limits(ApiLimits {
        max_json_bytes: 16 * 1024 * 1024,
        max_event_bytes: 1024 * 1024,
        max_items: 3,
    });
    let at_limit: Vec<Json> = serde_json::from_str(
        r#"[
            {"type":"namespace","name":"crm","tools":[
                {"type":"function","name":"lookup"},
                {"type":"function","name":"create"}
            ]}
        ]"#,
    )
    .unwrap();
    assert_eq!(prefix.tools(&at_limit).unwrap().len(), 2);
    let above_limit: Vec<Json> = serde_json::from_str(
        r#"[
            {"type":"namespace","name":"crm","tools":[
                {"type":"function","name":"lookup"},
                {"type":"function","name":"create"}
            ]},
            {"type":"function","name":"crm__lookup"}
        ]"#,
    )
    .unwrap();
    let error = prefix.tools(&above_limit).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion);
    assert_eq!(
        error.reason,
        "the request collected 4 items; the maximum is 3"
    );
    assert!(matches!(
        error.source,
        Some(CompactionSource::Limit(ApiLimitError::TooManyItems {
            observed: 4,
            limit: 3,
        }))
    ));
}

#[test]
fn prefix_rejects_null_function_call_output() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"type":"function_call_output","call_id":"call_null","output":null}]"#,
    )
    .unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    let error = prefix.messages(&items, &request).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion);
    assert!(matches!(
        error.source,
        Some(CompactionSource::Validation(
            RequestValidationError::Invalid {
                position: 0,
                kind,
                ..
            }
        )) if kind == "function_call_output"
    ));
}

#[test]
fn prefix_rejects_untyped_message_missing_fields() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let items: Vec<Json> = serde_json::from_str(r#"[{"role":"user"}]"#).unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    let error = prefix.messages(&items, &request).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion);
    assert!(matches!(
        error.source,
        Some(CompactionSource::Validation(
            RequestValidationError::Invalid {
                position: 0,
                kind,
                ..
            }
        )) if kind == "message"
    ));
}

#[test]
fn prefix_rejects_incomplete_output_content_block() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"type":"function_call_output","call_id":"call_block","output":[{"type":"input_text"}]}]"#,
    )
    .unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    let error = prefix.messages(&items, &request).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion);
    assert_eq!(error.model, "");
    assert!(matches!(
        error.source,
        Some(CompactionSource::Validation(
            RequestValidationError::Invalid {
                position: 0,
                kind,
                ..
            }
        )) if kind == "function_call_output"
    ));
}

#[test]
fn prefix_validation_accepts_every_item_kind() {
    let items: Vec<Json> = serde_json::from_str(
        r#"[
            {"type":"message","role":"user","content":"hi"}, {"type":"function_call","call_id":"call_a","name":"lookup","arguments":"{}"},
            {"type":"custom_tool_call","call_id":"call_b","input":"raw","name":"custom","caller":{"type":"direct"}}, {"type":"function_call_output","call_id":"call_a","output":"42","caller":{"type":"program","caller_id":"call_a"}},
            {"type":"custom_tool_call_output","call_id":"call_b","output":"raw"}, {"type":"computer_call","call_id":"call_c","id":"cu_1","pending_safety_checks":[],"status":"completed"},
            {"type":"computer_call_output","call_id":"call_c","output":{"type":"computer_screenshot"}}, {"type":"file_search_call","id":"fs_1","queries":["q"],"status":"completed"},
            {"type":"web_search_call","id":"ws_1","action":{"type":"search","query":"q"},"status":"completed"}, {"type":"tool_search_call","arguments":{}},
            {"type":"tool_search_output","tools":[]}, {"type":"additional_tools","role":"developer","tools":[]},
            {"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"thought"}]}, {"type":"compaction","encrypted_content":"enc"},
            {"type":"image_generation_call","id":"ig_1","result":null,"status":"completed"}, {"type":"code_interpreter_call","id":"ci_1","code":null,"container_id":"cnt","outputs":null,"status":"completed"},
            {"type":"local_shell_call","id":"ls_1","call_id":"call_d","status":"completed","action":{"type":"exec","command":["ls"],"env":{}}}, {"type":"local_shell_call_output","id":"ls_1","output":"ok"},
            {"type":"shell_call","call_id":"call_e","action":{"commands":["ls"]}}, {"type":"shell_call_output","call_id":"call_e","output":[{"outcome":{"type":"exit","exit_code":0},"stderr":"","stdout":"ok"}]},
            {"type":"apply_patch_call","call_id":"call_f","operation":{"type":"delete_file","path":"a.txt"},"status":"completed"}, {"type":"apply_patch_call_output","call_id":"call_f","status":"completed"},
            {"type":"mcp_list_tools","id":"mcp_1","server_label":"srv","tools":[{"name":"tool","input_schema":{}}]}, {"type":"mcp_approval_request","arguments":"{}","id":"mcp_2","name":"tool","server_label":"srv"},
            {"type":"mcp_approval_response","approval_request_id":"mcp_2","approve":true}, {"type":"mcp_call","arguments":"{}","id":"mcp_3","name":"tool","server_label":"srv"},
            {"type":"compaction_trigger"}, {"id":"item_ref","type":"item_reference"},
            {"type":"program","call_id":"call_g","code":"print(1)","fingerprint":"fp","id":"prog_1"}, {"type":"program_output","call_id":"call_g","id":"prog_1","result":"1","status":"completed"}
        ]"#,
    )
    .unwrap();
    assert_eq!(items.len(), 30);
    validate_input_items(&items).unwrap();
}

#[test]
fn prefix_rejects_program_caller_without_caller_id() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"type":"function_call_output","call_id":"call_caller","output":"42","caller":{"type":"program"}}]"#,
    )
    .unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    let error = prefix.messages(&items, &request).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion);
    assert!(
        error
            .reason
            .starts_with("input item 0 of type function_call_output is invalid")
    );
    assert!(matches!(
        error.source,
        Some(CompactionSource::Validation(
            RequestValidationError::Invalid {
                position: 0,
                kind,
                ..
            }
        )) if kind == "function_call_output"
    ));
}

#[test]
fn prefix_rejects_invalid_output_image_detail() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"type":"function_call_output","call_id":"call_image","output":[{"type":"input_image","detail":"unknown"}]}]"#,
    )
    .unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    let error = prefix.messages(&items, &request).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion);
    assert!(matches!(
        error.source,
        Some(CompactionSource::Validation(
            RequestValidationError::Invalid {
                position: 0,
                kind,
                ..
            }
        )) if kind == "function_call_output"
    ));
}

#[test]
fn prefix_rejects_invalid_output_file_detail() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"type":"function_call_output","call_id":"call_file","output":[{"type":"input_file","detail":"unknown"}]}]"#,
    )
    .unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    let error = prefix.messages(&items, &request).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion);
    assert!(matches!(
        error.source,
        Some(CompactionSource::Validation(
            RequestValidationError::Invalid {
                position: 0,
                kind,
                ..
            }
        )) if kind == "function_call_output"
    ));
}

#[test]
fn prefix_rejects_null_output_file_detail() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"type":"function_call_output","call_id":"call_null_detail","output":[{"type":"input_file","detail":null}]}]"#,
    )
    .unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    let error = prefix.messages(&items, &request).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion);
    assert!(matches!(
        error.source,
        Some(CompactionSource::Validation(
            RequestValidationError::Invalid {
                position: 0,
                kind,
                ..
            }
        )) if kind == "function_call_output"
    ));
}

#[test]
fn prefix_accepts_output_blocks_without_detail() {
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"type":"function_call_output","call_id":"call_blocks","output":[{"type":"input_image"},{"type":"input_file"}]}]"#,
    )
    .unwrap();
    validate_input_items(&items).unwrap();
}

#[test]
fn prefix_rejects_message_image_without_detail() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"type":"message","role":"user","content":[{"type":"input_image"}]}]"#,
    )
    .unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    let error = prefix.messages(&items, &request).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion);
    assert!(matches!(
        error.source,
        Some(CompactionSource::Validation(
            RequestValidationError::Invalid {
                position: 0,
                kind,
                ..
            }
        )) if kind == "message"
    ));
}

#[test]
fn prefix_rejects_null_message_file_detail() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"type":"message","role":"user","content":[{"type":"input_file","detail":null}]}]"#,
    )
    .unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    let error = prefix.messages(&items, &request).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion);
    assert!(matches!(
        error.source,
        Some(CompactionSource::Validation(
            RequestValidationError::Invalid {
                position: 0,
                kind,
                ..
            }
        )) if kind == "message"
    ));
}

#[test]
fn prefix_rejects_numeric_caller_type() {
    assert_conversion_invalid(
        r#"[{"type":"function_call_output","call_id":"call_numeric","output":"42","caller":{"type":0}}]"#,
        "function_call_output",
    );
}

#[test]
fn prefix_rejects_array_caller() {
    assert_conversion_invalid(
        r#"[{"type":"function_call_output","call_id":"call_array","output":"42","caller":["program","c"]}]"#,
        "function_call_output",
    );
}

#[test]
fn prefix_rejects_object_output_image_detail() {
    assert_conversion_invalid(
        r#"[{"type":"function_call_output","call_id":"call_image_object","output":[{"type":"input_image","detail":{"high":null}}]}]"#,
        "function_call_output",
    );
}

#[test]
fn prefix_rejects_object_output_file_detail() {
    assert_conversion_invalid(
        r#"[{"type":"function_call_output","call_id":"call_file_object","output":[{"type":"input_file","detail":{"auto":null}}]}]"#,
        "function_call_output",
    );
}

#[test]
fn prefix_rejects_object_message_image_detail() {
    assert_conversion_invalid(
        r#"[{"type":"message","role":"user","content":[{"type":"input_image","detail":{"high":null}}]}]"#,
        "message",
    );
}

#[test]
fn prefix_rejects_object_message_file_detail() {
    assert_conversion_invalid(
        r#"[{"type":"message","role":"user","content":[{"type":"input_file","detail":{"auto":null}}]}]"#,
        "message",
    );
}

#[test]
fn prefix_rejects_array_shaped_breakpoint() {
    assert_conversion_invalid(
        r#"[{"type":"function_call_output","call_id":"call_breakpoint","output":[{"type":"input_file","prompt_cache_breakpoint":["explicit"]}]}]"#,
        "function_call_output",
    );
}

#[test]
fn prefix_rejects_invalid_breakpoint_modes() {
    assert_conversion_invalid(
        r#"[{"type":"function_call_output","call_id":"call_mode","output":[{"type":"input_file","prompt_cache_breakpoint":{"mode":"implicit"}}]}]"#,
        "function_call_output",
    );
    assert_conversion_invalid(
        r#"[{"type":"function_call_output","call_id":"call_mode_type","output":[{"type":"input_file","prompt_cache_breakpoint":{"mode":0}}]}]"#,
        "function_call_output",
    );
    assert_conversion_invalid(
        r#"[{"type":"function_call_output","call_id":"call_mode_missing","output":[{"type":"input_file","prompt_cache_breakpoint":{}}]}]"#,
        "function_call_output",
    );
}

#[test]
fn prefix_accepts_typed_block_details_and_breakpoint() {
    let items: Vec<Json> = serde_json::from_str(
        r#"[
            {"type":"function_call_output","call_id":"call_blocks","output":[
                {"type":"input_image","detail":"low","prompt_cache_breakpoint":{"mode":"explicit"}},
                {"type":"input_image","detail":"high"},
                {"type":"input_image","detail":"auto"},
                {"type":"input_image","detail":"original"},
                {"type":"input_file","detail":"auto"},
                {"type":"input_file","detail":"low"},
                {"type":"input_file","detail":"high","prompt_cache_breakpoint":{"mode":"explicit"}}
            ]},
            {"type":"message","role":"user","content":[
                {"type":"input_image","detail":"high","prompt_cache_breakpoint":{"mode":"explicit"}},
                {"type":"input_file","detail":"auto","prompt_cache_breakpoint":{"mode":"explicit"}}
            ]}
        ]"#,
    )
    .unwrap();
    validate_input_items(&items).unwrap();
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

#[test]
fn prefix_tools_limit_ignores_non_namespace_tools_field() {
    let prefix = prefix_with_limits(ApiLimits {
        max_json_bytes: 16 * 1024 * 1024,
        max_event_bytes: 1024 * 1024,
        max_items: 1,
    });
    let tools: Vec<Json> = serde_json::from_str(
        r#"[{"type":"function","name":"lookup","tools":[{"type":"function","name":"member"}]}]"#,
    )
    .unwrap();
    assert_eq!(prefix.tools(&tools).unwrap().len(), 1);
}
