#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_message_scope::scoped_indices::GlobalSkipFlags;
use betterlite_guardrails::guardrail_registry::callback::CallbackScoping;
use betterlite_guardrails::guardrail_registry::classes::ClassBuilder as _;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_logging::callback_logger::hook_call::LoggingHookCall;
use betterlite_logging::mcp_tool_hook::dispatch::async_post_mcp_tool_call_hook;
use betterlite_logging::mcp_tool_hook::types::McpToolResult;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::live::{LiveLoggers, set_live_loggers};
use betterlite_models::decisions::Json;
use chrono::DateTime;
use indexmap::IndexMap;

use super::super::callback::LiveCallback;
use super::super::classes::GuardrailClasses;
use super::super::inspect_vendors::tests::fixtures::serve_purview;
use super::super::inspect_vendors::tests::test_ports::{gate_settings, one_mode};
use super::super::inspect_vendors::tests::vendor_support::purview_live;
use super::super::ports::ClassPorts;
use super::super::tests::test_ports::{keyed_store, ports};
use super::super::tests::{install, runtime};
use super::ClassLoggers;
use crate::guardrails::pre_call_hook::tests::support::logging;
use crate::guardrails::unified_guardrail::tests::support::registry;

const LOGGED: &str = r#"{"model":"gpt-4o","messages":[{"role":"user","content":"call me at 555-0100"}],"litellm_call_id":"call-1","litellm_params":{"metadata":{"user_api_key_user_id":"user-1"}},"standard_logging_object":{"id":"call-1","response_cost":0.25}}"#;
const ANSWER: &str = r#"{"id":"chatcmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"answer"}}]}"#;
const POLICY_LOGGING: &str =
    r#"{"guardrail":"tool_policy","mode":"logging_only","default_on":true}"#;
const POLICY_PRE_CALL: &str = r#"{"guardrail":"tool_policy","mode":"pre_call","default_on":true}"#;
const PRESIDIO_LOGGING: &str = r#"{"guardrail":"presidio","mode":"logging_only","default_on":true,"mock_redacted_text":{"text":"MASKED","items":[]}}"#;
const PAYLOAD: &str = r#"{"id":"call-1","trace_id":"trace-1","session_id":"session-1","call_type":"acompletion","response_cost":0.25,"status":"success","status_fields":{"llm_api_status":"success","guardrail_status":"not_run"},"total_tokens":0,"prompt_tokens":0,"completion_tokens":0,"startTime":0,"endTime":0,"completionStartTime":0,"response_time":0,"model_map_information":{},"model":"gpt-4o","api_base":"","metadata":{},"saved_cache_cost":0,"request_tags":[],"model_parameters":{},"hidden_params":{}}"#;

fn parse(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

fn logged() -> IndexMap<String, Json> {
    serde_json::from_str(LOGGED).unwrap()
}

fn call<'call>(
    kwargs: &'call mut IndexMap<String, Json>,
    result: &'call mut Json,
) -> LoggingHookCall<'call> {
    LoggingHookCall {
        kwargs,
        result,
        call_type: "acompletion",
    }
}

async fn held(settings: ClassPorts, id: &str, params: &str) -> Arc<dyn LiveLoggers> {
    let (rows, store) = runtime(settings);
    install(&rows, id, params).await;
    Arc::new(ClassLoggers {
        classes: Arc::new(GuardrailClasses::new(rows, store)),
        translations: Arc::new(registry()),
        global_flags: GlobalSkipFlags::default(),
    })
}

fn only(source: &dyn LiveLoggers) -> Arc<dyn CallbackLogger> {
    let mut loggers = source.loggers();
    assert_eq!(loggers.len(), 1);
    loggers.remove(0)
}

fn names(source: &dyn LiveLoggers) -> Vec<String> {
    source
        .loggers()
        .iter()
        .map(|logger| logger.callback_name().to_owned())
        .collect()
}

fn logging_object(kwargs: &IndexMap<String, Json>) -> IndexMap<String, Json> {
    let Some(Json::Object(logged)) = kwargs.get("standard_logging_object") else {
        panic!("the standard logging object is gone");
    };
    logged.clone()
}

fn information(kwargs: &IndexMap<String, Json>) -> Vec<Json> {
    let Some(Json::List(entries)) = logging_object(kwargs).get("guardrail_information").cloned()
    else {
        panic!("no guardrail_information list was recorded");
    };
    entries
}

fn text<'value>(value: &'value Json, field: &str) -> &'value str {
    let Json::Object(fields) = value else {
        panic!("{value:?} is not an object");
    };
    let Some(Json::Text(text)) = fields.get(field) else {
        panic!("{field} is not text in {value:?}");
    };
    text
}

fn json_reply(body: &str) -> Vec<u8> {
    reply("200 OK", &[("content-type", "application/json")], body)
}

#[tokio::test]
async fn held_logger_xecguard_logging_only_runs_its_own_scan() {
    let upstream = serve(
        json_reply(r#"{"decision":"SAFE","trace_id":"trace-1"}"#),
        Duration::ZERO,
    )
    .unwrap();
    let params = format!(
        r#"{{"guardrail":"xecguard","mode":"logging_only","default_on":true,"api_key":"explicit-key","api_base":"http://{}"}}"#,
        upstream.address
    );
    let logger = only(held(ports(), "xec", &params).await.as_ref());
    assert!(logger.is_custom_guardrail());
    let mut kwargs = logged();
    let mut result = parse(ANSWER);
    assert!(logger.runs_logging_hook(&kwargs).unwrap());
    logger
        .async_logging_hook(call(&mut kwargs, &mut result))
        .await
        .unwrap();
    let entries = information(&kwargs);
    assert_eq!(entries.len(), 1);
    assert_eq!(text(&entries[0], "guardrail_mode"), "logging_only");
    assert_eq!(text(&entries[0], "guardrail_status"), "success");
    // the float the scan never touched comes back as the same number
    let cost = logging_object(&kwargs).get("response_cost").cloned();
    assert_eq!(cost, Some(parse("0.25")));
    assert_eq!(kwargs.get("messages"), logged().get("messages"));
    assert_eq!(result, parse(ANSWER));
    assert!(upstream.finish().unwrap().body.contains("answer"));
}

#[tokio::test]
async fn held_logger_presidio_logging_only_masks_the_logged_messages() {
    let loggers = held(ports(), "pii", PRESIDIO_LOGGING).await.loggers();
    let [logger, output] = loggers.as_slice() else {
        panic!("the default Presidio scope installs input and output callbacks");
    };
    let mut kwargs = logged();
    let mut result = parse(ANSWER);
    assert!(logger.runs_logging_hook(&kwargs).unwrap());
    assert!(!output.runs_logging_hook(&kwargs).unwrap());
    logger
        .async_logging_hook(call(&mut kwargs, &mut result))
        .await
        .unwrap();
    let Some(Json::List(messages)) = kwargs.get("messages") else {
        panic!("the logged messages are gone");
    };
    assert_eq!(text(&messages[0], "content"), "MASKED");
}

#[tokio::test]
async fn held_logger_purview_logging_only_audits_through_its_own_hook() {
    let fixture = serve_purview(200, r#"{"policyActions":[]}"#).await;
    let (rows, store) = runtime(ports());
    let source = ClassLoggers {
        classes: Arc::new(GuardrailClasses::new(rows, store)),
        translations: Arc::new(registry()),
        global_flags: GlobalSkipFlags::default(),
    };
    let settings = ports();
    let gate = gate_settings("guard-purview", one_mode("logging_only"), true);
    let callback = Arc::new(LiveCallback {
        live: Arc::new(purview_live(&fixture.base, keyed_store())),
        base: Arc::new(GuardrailBase::new(gate, false).unwrap()),
        token: settings.token.clone(),
        scoping: CallbackScoping::default(),
        stream_parts: Arc::clone(&settings.stream_parts),
        clock: Arc::clone(&settings.clock),
    });
    let logger = source.held(callback);
    let mut kwargs = logged();
    let mut result = parse(ANSWER);
    assert!(logger.runs_logging_hook(&kwargs).unwrap());
    logger
        .async_logging_hook(call(&mut kwargs, &mut result))
        .await
        .unwrap();
    assert!(kwargs.contains_key("metadata"));
    assert!(fixture.requests() > 0);
    assert_eq!(result, parse(ANSWER));
}

#[tokio::test]
async fn held_logger_apply_only_guardrail_runs_the_default_scan() {
    let logger = only(held(ports(), "policy", POLICY_LOGGING).await.as_ref());
    let mut kwargs = logged();
    let mut result = parse(ANSWER);
    assert!(logger.runs_logging_hook(&kwargs).unwrap());
    logger
        .async_logging_hook(call(&mut kwargs, &mut result))
        .await
        .unwrap();
    let entries = information(&kwargs);
    assert!(!entries.is_empty());
    assert!(
        entries
            .iter()
            .all(|entry| text(entry, "guardrail_name") == "guard-policy"),
        "{entries:?}"
    );
    assert_eq!(kwargs.get("messages"), logged().get("messages"));
}

#[tokio::test]
async fn held_logger_pre_call_guardrail_is_skipped() {
    let logger = only(held(ports(), "policy", POLICY_PRE_CALL).await.as_ref());
    assert_eq!(logger.callback_name(), "guard-policy");
    assert!(!logger.runs_logging_hook(&logged()).unwrap());
}

#[tokio::test]
async fn held_logger_rubrik_queues_a_success_event() {
    let upstream = serve(json_reply("{}"), Duration::ZERO).unwrap();
    let params = format!(
        r#"{{"guardrail":"rubrik","mode":"post_call","api_key":"rubrik-key","api_base":"http://{}"}}"#,
        upstream.address
    );
    let mut settings = ports();
    // a batch of one flushes the queued event at once, so the fixture sees it
    settings.environment = Arc::new(BTreeMap::from([(
        "RUBRIK_BATCH_SIZE".to_owned(),
        "1".to_owned(),
    )]));
    let logger = only(held(settings, "rubrik", &params).await.as_ref());
    assert!(logger.reads_call_details());
    let event = Arc::new(LoggerEvent {
        payload: Arc::new(serde_json::from_str(PAYLOAD).unwrap()),
        dynamic_params: Arc::new(Json::Null),
        litellm_metadata: Arc::new(IndexMap::new()),
        stream: false,
        guardrail_snapshot: None,
    });
    let success = Arc::new(SuccessCall {
        call_details: logged(),
        response: parse(ANSWER),
        message_logging_redacted: false,
        upstream: None,
    });
    logger.async_log_success_call(event, success).await.unwrap();
    let sent = upstream.finish().unwrap();
    assert!(sent.body.contains("call-1"), "{}", sent.body);
}

#[tokio::test]
async fn held_logger_cisco_mcp_blocks_a_tool_result_through_the_walk() {
    let upstream = serve(json_reply(r#"{"action":"block"}"#), Duration::ZERO).unwrap();
    let params = format!(
        r#"{{"guardrail":"cisco_ai_defense","mode":"during_mcp_call","default_on":true,"api_key":"cisco-key","api_base":"http://{}","inspection_type":"mcp"}}"#,
        upstream.address
    );
    let source = held(ports(), "cisco", &params).await;
    let mut callbacks = CallbackRegistry::new(10);
    set_live_loggers(&mut callbacks, source);
    let registry = RwLock::new(callbacks);
    let mut state = logging();
    state.model_call_details.insert(
        "mcp_tool_name".to_owned(),
        Json::Text("get_weather".to_owned()),
    );
    state
        .model_call_details
        .insert("metadata".to_owned(), Json::Object(IndexMap::new()));
    let tool_result = McpToolResult {
        content: vec![parse(r#"{"type":"text","text":"secret"}"#)],
        structured_content: None,
        is_error: false,
    };
    let time = DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00").unwrap();
    let rewritten =
        async_post_mcp_tool_call_hook(&mut state, &registry, tool_result, time, time).await;
    let blocked = text(&rewritten.content[0], "text");
    assert!(
        blocked.contains("Blocked by Cisco AI Defense Guardrail"),
        "{blocked}"
    );
    upstream.finish().unwrap();
}

#[tokio::test]
async fn held_logger_removing_a_guardrail_removes_its_logger() {
    let (rows, store) = runtime(ports());
    install(&rows, "first", POLICY_LOGGING).await;
    install(&rows, "second", POLICY_LOGGING).await;
    let source = ClassLoggers {
        classes: Arc::new(GuardrailClasses::new(rows, Arc::clone(&store))),
        translations: Arc::new(registry()),
        global_flags: GlobalSkipFlags::default(),
    };
    assert_eq!(names(&source), ["guard-first", "guard-second"]);
    store.remove("first");
    assert_eq!(names(&source), ["guard-second"]);
}
