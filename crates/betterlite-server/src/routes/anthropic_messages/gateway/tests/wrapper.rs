#![cfg(test)]

use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_error::error::ErrorClass;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::hooks::{DeploymentHook, Guardrail, HookError};
use chrono::DateTime;
use rstest::rstest;

use super::bridge_log::routed_request;
use super::clock;
use super::{
    COMPLETION, GatewayMessagesDispatch, MESSAGE, answering, anthropic_config, anthropic_request,
    chat_config, error_of, no_interceptors, openai_request,
};
use crate::api::anthropic_messages_routes::tests::support::{CALL_ID, logging_state};
use crate::messages_call::outcome::MessagesDispatch as _;
use crate::proxy_logging::failure_ports::tests::{SeenFailures, record_failures};
use crate::routes::tests::state_for;
use crate::state::ServerState;
use crate::state::sdk_callbacks::list::SdkCallbackEntry;

const START: i32 = 1_800_000_000;
const SEND: i32 = 1_800_000_010;
const SETTLED: i32 = 1_800_000_100;

struct Policy {
    now: Arc<AtomicI32>,
    seen: Arc<SeenFailures>,
    reject_pre: bool,
}

impl CallbackLogger for Policy {
    fn callback_name(&self) -> &'static str {
        "deployment_policy"
    }
}

#[async_trait]
impl DeploymentHook for Policy {
    fn guardrail(&self) -> Option<Guardrail> {
        Some(Guardrail {
            name: None,
            default_on: true,
        })
    }

    async fn pre_call_deployment_hook(
        &self,
        _request: &mut RequestMap,
        _call_type: Option<CallType>,
    ) -> Result<Option<RequestMap>, HookError> {
        self.now.store(SEND, Ordering::SeqCst);
        if self.reject_pre {
            return Err(HookError::Failed {
                hook: "policy".to_owned(),
                message: "request rejected".to_owned(),
            });
        }
        Ok(None)
    }

    async fn success_deployment_hook(
        &self,
        _request: &RequestMap,
        _response: &Json,
        _call_type: Option<CallType>,
    ) -> Result<Option<Json>, HookError> {
        self.now.store(SETTLED, Ordering::SeqCst);
        Err(HookError::Failed {
            hook: "policy".to_owned(),
            message: "answer rejected".to_owned(),
        })
    }

    async fn failure_deployment_hook(
        &self,
        _request: &RequestMap,
        _error: &ErrorClass,
        _call_type: Option<CallType>,
        _fallback_depth: Option<i64>,
    ) -> Result<(), HookError> {
        assert!(self.seen.call_ids().is_empty());
        self.now.store(SETTLED, Ordering::SeqCst);
        Ok(())
    }
}

fn with_policy(
    server: &Arc<ServerState>,
    reject_pre: bool,
) -> (GatewayMessagesDispatch, Arc<SeenFailures>, Arc<AtomicI32>) {
    let seen = record_failures(server);
    let now = Arc::new(AtomicI32::new(START));
    let policy = Policy {
        now: Arc::clone(&now),
        seen: Arc::clone(&seen),
        reject_pre,
    };
    let callbacks = SdkCallbackEntry {
        name: "policy".to_owned(),
        deployment: Some(Arc::new(policy)),
        agentic: None,
        pre_request: None,
        search: None,
    };
    server
        .sdk_callbacks
        .replace("policy", Some(callbacks))
        .unwrap();
    let time = Arc::clone(&now);
    let dispatch = GatewayMessagesDispatch::new(
        server,
        no_interceptors(),
        Arc::new(move || {
            DateTime::from_timestamp(i64::from(time.load(Ordering::SeqCst)), 0)
                .unwrap()
                .fixed_offset()
        }),
    );
    (dispatch, seen, now)
}

#[rstest]
#[case::pre_hook("200 OK", true, "request rejected", SEND, "")]
#[case::success_hook("200 OK", false, "answer rejected", SETTLED, "")]
#[case::send("500 Internal Server Error", false, "", SEND, "anthropic")]
#[tokio::test]
async fn gateway_failure_log_deployment_hooks_precede_the_timed_failure(
    #[case] status: &str,
    #[case] reject_pre: bool,
    #[case] message: &str,
    #[case] end: i32,
    #[case] provider_name: &str,
) {
    let (base, provider) = if reject_pre {
        ("http://127.0.0.1:1".to_owned(), None)
    } else {
        let wire = reply(status, &[("content-type", "application/json")], MESSAGE);
        let upstream = serve(wire, Duration::ZERO).unwrap();
        (format!("http://{}", upstream.address), Some(upstream))
    };
    let server = state_for(&anthropic_config(&base));
    let (dispatch, seen, now) = with_policy(&server, reject_pre);
    let mut request = logging_state();
    request.custom_llm_provider = Some("anthropic".to_owned());
    let state = Arc::new(Mutex::new(request));
    let sent = dispatch
        .dispatch(anthropic_request(&base, ""), Some(Arc::clone(&state)))
        .await;
    let failure = error_of(sent);
    if let Some(sent_to) = provider {
        sent_to.finish().unwrap();
        assert_eq!(now.load(Ordering::SeqCst), SETTLED);
    }
    if message.is_empty() {
        assert_eq!(failure.status(), 500);
    } else {
        assert!(failure.to_string().contains(message));
    }
    assert_eq!(seen.call_ids(), vec![Some(CALL_ID.to_owned())]);
    let details = serde_json::to_value(&state.lock().unwrap().model_call_details).unwrap();
    let logged = &details["standard_logging_object"];
    assert_eq!(logged["startTime"].as_f64(), Some(1_800_000_000.0_f64));
    assert_eq!(logged["endTime"].as_f64(), Some(f64::from(end)));
    assert_eq!(logged["error_information"]["llm_provider"], provider_name);
}

#[tokio::test]
async fn gateway_failure_log_a_native_rate_limit_preserves_provider_and_category() {
    let wire = reply(
        "429 Too Many Requests",
        &[("content-type", "application/json")],
        r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#,
    );
    let upstream = serve(wire, Duration::ZERO).unwrap();
    let base = format!("http://{}", upstream.address);
    let server = state_for(&anthropic_config(&base));
    let seen = record_failures(&server);
    let dispatch = GatewayMessagesDispatch::new(&server, no_interceptors(), clock());
    let state = Arc::new(Mutex::new(logging_state()));
    let sent = dispatch
        .dispatch(anthropic_request(&base, ""), Some(Arc::clone(&state)))
        .await;
    assert_eq!(error_of(sent).status(), 429);
    upstream.finish().unwrap();
    assert_eq!(seen.call_ids(), vec![Some(CALL_ID.to_owned())]);
    let details: JsonValue =
        serde_json::to_value(&state.lock().unwrap().model_call_details).unwrap();
    let information = &details["standard_logging_object"]["error_information"];
    assert_eq!(information["error_class"], "RateLimitError");
    assert_eq!(information["error_code"], "429");
    assert_eq!(information["llm_provider"], "anthropic");
    assert_eq!(
        information["error_rate_limit_category"],
        "vendor_rate_limit"
    );
}

#[tokio::test]
async fn gateway_failure_log_a_bridge_starts_its_clock_after_the_outer_pre_hook() {
    let server = state_for(&chat_config("http://127.0.0.1:1/v1"));
    let (dispatch, seen, _now) = with_policy(&server, false);
    let state = Arc::new(Mutex::new(logging_state()));
    let data = openai_request(r#","model_info":"invalid""#);
    let sent = dispatch.dispatch(data, Some(Arc::clone(&state))).await;
    assert_eq!(error_of(sent).status(), 400);
    assert_eq!(seen.call_ids(), vec![Some(CALL_ID.to_owned())]);
    let details = serde_json::to_value(&state.lock().unwrap().model_call_details).unwrap();
    let logged = &details["standard_logging_object"];
    assert_eq!(logged["startTime"].as_f64(), Some(1_800_000_010.0_f64));
    assert_eq!(logged["endTime"].as_f64(), Some(1_800_000_010.0_f64));
}

#[tokio::test]
async fn gateway_failure_log_a_rejected_bridge_reply_uses_the_outer_wrapper() {
    let upstream = answering(COMPLETION);
    let server = state_for(&chat_config(&format!("http://{}/v1", upstream.address)));
    let (dispatch, seen, _now) = with_policy(&server, false);
    let mut request = logging_state();
    request.custom_llm_provider = Some("anthropic".to_owned());
    request.deferred.defer_async_logging = true;
    let state = Arc::new(Mutex::new(request));
    let sent = dispatch
        .dispatch(routed_request(&server, ""), Some(Arc::clone(&state)))
        .await;
    assert!(error_of(sent).to_string().contains("answer rejected"));
    let provider = upstream.finish().unwrap();
    assert!(provider.line.contains("/chat/completions"));
    assert_eq!(seen.call_ids(), vec![Some(CALL_ID.to_owned())]);
    let details = serde_json::to_value(&state.lock().unwrap().model_call_details).unwrap();
    let logged = &details["standard_logging_object"];
    assert_eq!(logged["startTime"].as_f64(), Some(f64::from(START)));
    assert_eq!(logged["endTime"].as_f64(), Some(f64::from(SETTLED)));
    assert_eq!(logged["error_information"]["llm_provider"], "");
}
