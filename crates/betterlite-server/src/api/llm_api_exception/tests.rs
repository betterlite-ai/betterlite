#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};
use betterlite_error::proxy_model_not_found::ProxyModelNotFoundError;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use betterlite_reporting::bug_report::notice::{NOTICE_PREFIX, strip_bug_report_notice};
use betterlite_reporting::safe_proxy_config::ProxyConfigSnapshot;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use bytes::Bytes;
use rstest::rstest;
use tempfile::NamedTempFile;
use tracing::subscriber::set_default;
use url::Url;

use super::convert::{Raised, RouteCallError};
use super::{
    FailureCall, LlmApiAnswer, LlmApiFailure, PlainFailure, StatusAnswer, handle_llm_api_exception,
};
use crate::api::proxy_diagnostics::BugReportNotices;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::messages_call::steps::CallStepError;
use crate::messages_call::{CallFailure, Context, MessagesCallError};
use crate::pre_call::failure::PreCallFailure;
use crate::proxy_logging::testing::{TestProxyLogging, proxy_logging};

const REDACTOR_KEY_LENGTH: usize = 20;
const CHAT_URL: &str = "http://localhost:4000/v1/chat/completions";

struct Setting {
    key: UserAPIKeyAuth,
    redactor: Redactor,
    notices: BugReportNotices,
    harness: TestProxyLogging,
}

fn setting(enabled: bool) -> Setting {
    Setting {
        key: UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap(),
        redactor: Redactor::new(REDACTOR_KEY_LENGTH).unwrap(),
        notices: BugReportNotices {
            enabled,
            snapshot: ProxyConfigSnapshot::default(),
            dockerenv: PathBuf::from("/missing/dockerenv"),
        },
        harness: proxy_logging().unwrap(),
    }
}

async fn handled(setting: &Setting, failure: LlmApiFailure, data: JsonMap) -> LlmApiAnswer {
    let call = FailureCall {
        key: &setting.key,
        data,
        call_id: Some("call-7"),
        model_id: Some("model-7"),
        version: Some("1.2.3"),
        redactor: &setting.redactor,
        notices: &setting.notices,
        timing: DetailedTiming::default(),
        logging: None,
    };
    handle_llm_api_exception(failure, call, &setting.harness.logging).await
}

fn plain(status: Option<u16>, message: &str) -> PlainFailure {
    PlainFailure {
        status,
        message: message.to_owned(),
        error_type: None,
        param: None,
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
        headers: BTreeMap::new(),
        response_headers: BTreeMap::new(),
        timeout: None,
        attribute_error: false,
        cooldown_seconds: None,
        hook: None,
    }
}

fn other(failure: PlainFailure) -> LlmApiFailure {
    LlmApiFailure::Other(Box::new(failure))
}

fn pairs(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn map(text: &str) -> JsonMap {
    serde_json::from_str(text).unwrap()
}

fn proxied(answer: LlmApiAnswer) -> ProxyException {
    let LlmApiAnswer::Proxy(exception) = answer else {
        panic!("the handler answered no ProxyException");
    };
    *exception
}

fn exception(headers: BTreeMap<String, String>) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: "the key is over its budget".to_owned(),
        error_type: "budget_exceeded".to_owned(),
        param: Some("key".to_owned()),
        code: ExceptionCode::Status(400),
        headers,
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

// the handler's log lines, written to a file the subscriber shares
async fn logged(setting: &Setting, failure: LlmApiFailure, data: JsonMap) -> String {
    let sink = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(Arc::new(sink.reopen().unwrap()))
        .finish();
    let guard = set_default(subscriber);
    handled(setting, failure, data).await;
    drop(guard);
    fs::read_to_string(sink.path()).unwrap()
}

// the issue form's description field of the logged notice, decoded
fn notice_description(text: &str) -> Option<String> {
    let start = text.find("https://github.com/BerriAI/litellm/issues/new")?;
    let url = text.get(start..)?.split_whitespace().next()?;
    Url::parse(url)
        .ok()?
        .query_pairs()
        .find(|(name, _)| name == "description")
        .map(|(_, value)| value.into_owned())
}

fn failure_status(failure: &LlmApiFailure) -> Option<u16> {
    match failure {
        LlmApiFailure::Other(plain) => plain.status,
        LlmApiFailure::Http { status, .. } | LlmApiFailure::Upstream { status, .. } => {
            Some(*status)
        }
        LlmApiFailure::Proxy(exception) => exception.code.parse().ok(),
    }
}

#[tokio::test]
async fn a_proxy_failure_keeps_its_safe_headers_under_the_custom_and_callback_headers() {
    let setting = setting(true);
    setting.harness.hooks.set_headers(pairs(&[
        ("x-callback", "2"),
        ("content-type", "text/plain"),
    ]));
    let own = pairs(&[
        ("x-own", "1"),
        ("transfer-encoding", "chunked"),
        ("x-litellm-call-id", "stale"),
    ]);
    let failure = LlmApiFailure::Proxy(Box::new(exception(own)));
    let answered = proxied(handled(&setting, failure, JsonMap::new()).await);
    assert_eq!(answered.message, "the key is over its budget");
    assert_eq!(answered.code, "400");
    assert_eq!(answered.param.as_deref(), Some("key"));
    let headers = &answered.headers;
    assert_eq!(headers.get("x-own").map(String::as_str), Some("1"));
    assert_eq!(
        headers.get("x-litellm-call-id").map(String::as_str),
        Some("call-7")
    );
    assert_eq!(
        headers.get("x-litellm-model-id").map(String::as_str),
        Some("model-7")
    );
    assert_eq!(
        headers.get("x-litellm-version").map(String::as_str),
        Some("1.2.3")
    );
    assert_eq!(headers.get("x-callback").map(String::as_str), Some("2"));
    assert!(!headers.contains_key("transfer-encoding"));
    assert!(!headers.contains_key("content-type"));
    assert!(!headers.contains_key("retry-after"));
    assert_eq!(setting.harness.hooks.calls().failures, 1);
    assert_eq!(setting.harness.hooks.calls().headers, 1);
}

#[rstest]
#[case::text(404, r#""not here""#, "not here", None)]
#[case::error_object(
    403,
    r#"{"error":"denied","reason":"policy"}"#,
    "denied",
    Some("policy")
)]
#[tokio::test]
async fn an_http_failure_becomes_a_proxy_exception_from_its_detail(
    #[case] status: u16,
    #[case] detail: &str,
    #[case] message: &str,
    #[case] reason: Option<&str>,
) {
    let setting = setting(true);
    let failure = LlmApiFailure::Http {
        status,
        detail: serde_json::from_str(detail).unwrap(),
        headers: pairs(&[("x-ignored", "1")]),
    };
    let answered = proxied(handled(&setting, failure, JsonMap::new()).await);
    assert_eq!(answered.message, message);
    assert_eq!(answered.code, status.to_string());
    assert_eq!(answered.error_type, openai_error_type_for(status));
    assert_eq!(answered.param, None);
    assert_eq!(
        answered
            .provider_specific_fields
            .get("reason")
            .and_then(JsonValue::as_str),
        reason
    );
    assert_eq!(
        answered.headers.get("x-ignored").map(String::as_str),
        Some("1")
    );
}

#[tokio::test]
async fn an_upstream_failure_is_the_status_answer_with_the_body_text() {
    let setting = setting(true);
    let failure = LlmApiFailure::Upstream {
        status: 429,
        body: Bytes::from_static(b"slow down"),
        headers: pairs(&[("server", "upstream")]),
    };
    let LlmApiAnswer::Status(answer) = handled(&setting, failure, JsonMap::new()).await else {
        panic!("an upstream failure answered no status");
    };
    assert_eq!(answer.status, 429);
    assert_eq!(
        answer.detail,
        JsonValue::Object(map(r#"{"error":"slow down"}"#))
    );
    assert_eq!(
        answer
            .headers
            .get("llm_provider-server")
            .map(String::as_str),
        Some("upstream")
    );
    assert_eq!(
        answer.headers.get("x-litellm-call-id").map(String::as_str),
        Some("call-7")
    );
}

#[tokio::test]
async fn an_upstream_body_that_is_not_utf8_is_a_500_status_answer() {
    let setting = setting(true);
    let failure = LlmApiFailure::Upstream {
        status: 429,
        body: Bytes::from_static(&[0xff, 0xfe]),
        headers: BTreeMap::new(),
    };
    let answer = handled(&setting, failure, JsonMap::new()).await;
    let LlmApiAnswer::Status(StatusAnswer { status, detail, .. }) = answer else {
        panic!("an upstream failure answered no status");
    };
    assert_eq!(status, 500);
    assert_eq!(
        detail,
        JsonValue::from("the provider's error body is not UTF-8")
    );
}

#[tokio::test]
async fn an_attribute_error_is_the_invalid_request_400() {
    let setting = setting(true);
    let failure = other(PlainFailure {
        attribute_error: true,
        param: Some("messages".to_owned()),
        error_type: Some("api_connection_error".to_owned()),
        ..plain(Some(503), "'NoneType' object has no attribute 'get'")
    });
    let answered = proxied(handled(&setting, failure, JsonMap::new()).await);
    assert_eq!(
        answered.message,
        "Invalid request format: 'NoneType' object has no attribute 'get'"
    );
    assert_eq!(answered.code, "400");
    assert_eq!(answered.error_type, "invalid_request_error");
    assert_eq!(answered.param, None);
}

#[rstest]
#[case::below(Some(399), "500")]
#[case::lowest(Some(400), "400")]
#[case::highest(Some(599), "599")]
#[case::above(Some(600), "500")]
#[case::missing(None, "500")]
#[tokio::test]
async fn the_code_is_the_status_from_400_to_599_and_500_otherwise(
    #[case] status: Option<u16>,
    #[case] code: &str,
) {
    let setting = setting(true);
    let answered = proxied(handled(&setting, other(plain(status, "boom")), JsonMap::new()).await);
    assert_eq!(answered.code, code);
    let expected_type = openai_error_type_for(code.parse().unwrap());
    assert_eq!(answered.error_type, expected_type);
}

#[rstest]
#[case::carried(Some("custom_type"), Some("model"), "custom_type", Some("model"))]
#[case::python_none(Some("None"), Some("None"), "rate_limit_error", None)]
#[case::absent(None, None, "rate_limit_error", None)]
#[tokio::test]
async fn the_carried_type_and_param_win_unless_they_read_none(
    #[case] error_type: Option<&str>,
    #[case] param: Option<&str>,
    #[case] expected_type: &str,
    #[case] expected_param: Option<&str>,
) {
    let setting = setting(true);
    let fields = BTreeMap::from([("retry".to_owned(), JsonValue::from(true))]);
    let failure = other(PlainFailure {
        error_type: error_type.map(str::to_owned),
        param: param.map(str::to_owned),
        openai_code: Some("rate_limited".to_owned()),
        provider_specific_fields: fields.clone(),
        ..plain(Some(429), "slow down")
    });
    let answered = proxied(handled(&setting, failure, JsonMap::new()).await);
    assert_eq!(answered.error_type, expected_type);
    assert_eq!(answered.param.as_deref(), expected_param);
    assert_eq!(answered.openai_code.as_deref(), Some("rate_limited"));
    assert_eq!(answered.provider_specific_fields, fields);
}

#[tokio::test]
async fn the_message_loses_its_bug_report_notice_and_internal_details() {
    let setting = setting(true);
    let message = format!(
        "boom\nTraceback (most recent call last):\n  File \"main.py\"\n{NOTICE_PREFIX} File it with one click: https://example.test"
    );
    let answered =
        proxied(handled(&setting, other(plain(Some(500), &message)), JsonMap::new()).await);
    let expected = setting
        .redactor
        .redact_internal_details(strip_bug_report_notice(&message));
    assert_eq!(answered.message, expected);
    assert!(answered.message.starts_with("boom"), "{}", answered.message);
    assert!(!answered.message.contains(NOTICE_PREFIX));
    assert!(!answered.message.contains("Traceback"));
}

#[rstest]
#[case::fraction(Some(12.5_f64), Some("13"))]
#[case::whole(Some(12.0_f64), Some("12"))]
#[case::small(Some(0.1_f64), Some("1"))]
#[case::zero(Some(0.0_f64), None)]
#[case::absent(None, None)]
#[tokio::test]
async fn retry_after_is_the_ceiling_of_a_positive_cooldown(
    #[case] cooldown: Option<f64>,
    #[case] expected: Option<&str>,
) {
    let setting = setting(true);
    let failure = other(PlainFailure {
        cooldown_seconds: cooldown,
        ..plain(Some(429), "No deployments available")
    });
    let answered = proxied(handled(&setting, failure, JsonMap::new()).await);
    assert_eq!(
        answered.headers.get("retry-after").map(String::as_str),
        expected
    );
}

#[tokio::test]
async fn the_provider_headers_stand_in_when_the_failure_has_none_of_its_own() {
    let setting = setting(true);
    let failure = other(PlainFailure {
        response_headers: pairs(&[("x-request-id", "r-1")]),
        timeout: Some(2.5_f64),
        ..plain(Some(502), "bad gateway")
    });
    let answered = proxied(handled(&setting, failure, JsonMap::new()).await);
    assert_eq!(
        answered
            .headers
            .get("llm_provider-x-request-id")
            .map(String::as_str),
        Some("r-1")
    );
    let own = other(PlainFailure {
        headers: pairs(&[("x-own", "1")]),
        response_headers: pairs(&[("x-request-id", "r-1")]),
        ..plain(Some(502), "bad gateway")
    });
    let kept = proxied(handled(&setting, own, JsonMap::new()).await);
    assert_eq!(kept.headers.get("x-own").map(String::as_str), Some("1"));
    assert!(!kept.headers.contains_key("llm_provider-x-request-id"));
}

#[tokio::test]
async fn a_failure_hook_replacement_answers_instead() {
    let setting = setting(true);
    setting.harness.hooks.set_failure(Some(HttpException {
        status: 418,
        detail: "short and stout".to_owned(),
    }));
    let failure = other(plain(Some(500), "boom"));
    let answered = proxied(handled(&setting, failure, JsonMap::new()).await);
    assert_eq!(answered.code, "418");
    assert_eq!(answered.message, "short and stout");
}

#[rstest]
#[case::disconnect(499, "Client disconnected the request", "INFO", "client disconnected")]
#[case::other_499(
    499,
    "Client went away",
    "ERROR",
    "Exception occured - litellm_call_id=call-7"
)]
#[case::not_499(500, "Client disconnected the request", "ERROR", "Exception occured")]
#[tokio::test]
async fn the_log_line_is_an_error_except_for_a_client_disconnect(
    #[case] status: u16,
    #[case] detail: &str,
    #[case] level: &str,
    #[case] line: &str,
) {
    let setting = setting(true);
    let failure = LlmApiFailure::Http {
        status,
        detail: JsonValue::from(detail),
        headers: BTreeMap::new(),
    };
    let text = logged(&setting, failure, JsonMap::new()).await;
    let found = text
        .lines()
        .find(|entry| entry.contains("_handle_llm_api_exception"))
        .unwrap();
    assert!(found.contains(level), "{found}");
    assert!(found.contains(line), "{found}");
}

#[rstest]
#[case::known_route(CHAT_URL, "Endpoint / call: /v1/chat/completions")]
#[case::unknown_route("http://localhost:4000/not/a/route", "Endpoint / call: unknown")]
#[tokio::test]
async fn a_failure_with_no_status_logs_the_bug_report_notice_with_the_call_fields(
    #[case] url: &str,
    #[case] endpoint: &str,
) {
    let setting = setting(true);
    let data = map(&format!(
        r#"{{"proxy_server_request":{{"url":"{url}"}},"custom_llm_provider":"gemini","stream":true}}"#
    ));
    let text = logged(&setting, other(plain(None, "boom")), data).await;
    assert!(text.contains(NOTICE_PREFIX), "{text}");
    let description = notice_description(&text).unwrap();
    assert!(description.contains(endpoint), "{description}");
    assert!(description.contains("Provider: gemini"), "{description}");
    assert!(description.contains("Stream: true"), "{description}");
}

#[rstest]
#[case::with_status(true, Some(500))]
#[case::disabled_link(false, None)]
#[tokio::test]
async fn no_bug_report_notice_for_a_status_or_a_disabled_link(
    #[case] enabled: bool,
    #[case] status: Option<u16>,
) {
    let setting = setting(enabled);
    let data = map(&format!(
        r#"{{"proxy_server_request":{{"url":"{CHAT_URL}"}}}}"#
    ));
    let text = logged(&setting, other(plain(status, "boom")), data).await;
    assert!(!text.contains(NOTICE_PREFIX), "{text}");
}

#[rstest]
#[case::user_config(MessagesCallError::UserConfig, Some(400))]
#[case::blocked(MessagesCallError::Blocked, Some(403))]
#[case::missing_model(MessagesCallError::MissingModel, None)]
#[case::context(
    MessagesCallError::Context(Context { status: 422, message: "too long".to_owned() }),
    Some(422)
)]
#[case::not_found(
    MessagesCallError::NotFound(ProxyModelNotFoundError::new(
        "agenerate_content",
        "absent",
        true
    )),
    Some(400)
)]
fn a_call_step_error_keeps_its_status(
    #[case] error: MessagesCallError,
    #[case] expected: Option<u16>,
) {
    let failure = LlmApiFailure::from(RouteCallError {
        route_type: "agenerate_content",
        error,
    });
    assert_eq!(failure_status(&failure), expected);
}

#[test]
fn user_config_names_the_route_type() {
    let failure = LlmApiFailure::from(RouteCallError {
        route_type: "agenerate_content",
        error: MessagesCallError::UserConfig,
    });
    assert_eq!(
        failure.to_string(),
        "user_config is not supported on agenerate_content"
    );
}

#[test]
fn an_unknown_model_is_the_http_failure_with_its_error_detail() {
    let failure = LlmApiFailure::from(RouteCallError {
        route_type: "agenerate_content",
        error: MessagesCallError::NotFound(ProxyModelNotFoundError::new(
            "agenerate_content",
            "absent",
            true,
        )),
    });
    let LlmApiFailure::Http { status, detail, .. } = failure else {
        panic!("an unknown model is no HTTP failure");
    };
    assert_eq!(status, 400);
    assert!(
        detail
            .get("error")
            .and_then(JsonValue::as_str)
            .is_some_and(|text| text.starts_with("agenerate_content: Invalid model name")),
        "{detail}"
    );
}

#[test]
fn a_missing_param_is_a_proxy_exception_naming_the_param() {
    let failure = LlmApiFailure::from(RouteCallError {
        route_type: "agenerate_content",
        error: MessagesCallError::Steps(CallStepError::MissingParam {
            route: "agenerate_content".to_owned(),
            param: "contents".to_owned(),
        }),
    });
    let LlmApiFailure::Proxy(exception) = failure else {
        panic!("a missing param is no ProxyException");
    };
    assert_eq!(exception.code, "400");
    assert_eq!(exception.param.as_deref(), Some("contents"));
    assert_eq!(exception.error_type, "invalid_request_error");
}

#[test]
fn a_call_failure_carries_its_fields_and_cooldown() {
    let failure = LlmApiFailure::from(RouteCallError {
        route_type: "agenerate_content",
        error: MessagesCallError::Call(Box::new(CallFailure {
            status: Some(429),
            message: "No deployments available".to_owned(),
            error_type: Some("rate_limit_error".to_owned()),
            param: Some("model".to_owned()),
            headers: pairs(&[("x-own", "1")]),
            timeout: Some(3.0_f64),
            cooldown: Some(12.5_f64),
            provider_headers: None,
        })),
    });
    let LlmApiFailure::Other(plain) = failure else {
        panic!("a call failure is no plain failure");
    };
    assert_eq!(plain.status, Some(429));
    assert_eq!(plain.message, "No deployments available");
    assert_eq!(plain.error_type.as_deref(), Some("rate_limit_error"));
    assert_eq!(plain.param.as_deref(), Some("model"));
    assert_eq!(plain.headers, pairs(&[("x-own", "1")]));
    assert_eq!(plain.timeout, Some(3.0_f64));
    assert_eq!(plain.cooldown_seconds, Some(12.5_f64));
}

// the names the two cases tell apart, beside the x-litellm- headers every answer carries
const WATCHED_HEADERS: [&str; 4] = [
    "x-own",
    "llm_provider-x-request-id",
    "llm_provider-x-ratelimit-remaining-requests",
    "x-ratelimit-remaining-requests",
];

// a CallFailure built from a router failure: its own headers, else the provider's through get_response_headers
#[rstest]
#[case::projected(
    &[],
    &[
        ("llm_provider-x-request-id", "r-9"),
        ("llm_provider-x-ratelimit-remaining-requests", "7"),
        ("x-ratelimit-remaining-requests", "7"),
    ]
)]
#[case::own_headers_win(&[("x-own", "1")], &[("x-own", "1")])]
#[tokio::test]
async fn provider_headers_answer_unless_the_call_failure_has_its_own(
    #[case] own: &[(&str, &str)],
    #[case] expected: &[(&str, &str)],
) {
    let setting = setting(true);
    let provider: ResponseHeaders = [
        ("x-request-id", "r-9"),
        ("x-ratelimit-remaining-requests", "7"),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value.to_owned()))
    .collect();
    let failure = LlmApiFailure::from(RouteCallError {
        route_type: "acompletion",
        error: MessagesCallError::Call(Box::new(CallFailure {
            status: Some(429),
            message: "rate limited".to_owned(),
            error_type: Some("rate_limit_error".to_owned()),
            param: None,
            headers: pairs(own),
            timeout: None,
            cooldown: None,
            provider_headers: Some(Box::new(provider)),
        })),
    });
    let mut answered = proxied(handled(&setting, failure, JsonMap::new()).await);
    answered
        .headers
        .retain(|name, _| WATCHED_HEADERS.contains(&name.as_str()));
    assert_eq!(answered.headers, pairs(expected));
}

#[rstest]
#[case::http(ProxyHookError::Http { status: 451, detail: "gone".to_owned() }, Some(451))]
#[case::guardrail(
    ProxyHookError::GuardrailRaised {
        message: "blocked".to_owned(),
        guardrail_name: None,
        status: 422,
        blocked_content: true,
    },
    Some(422)
)]
#[case::rejected(
    ProxyHookError::RejectedRequest { message: "no".to_owned(), model: "m".to_owned() },
    Some(400)
)]
#[case::other(ProxyHookError::Other("hook broke".to_owned()), None)]
fn a_hook_error_keeps_its_status(#[case] error: ProxyHookError, #[case] expected: Option<u16>) {
    assert_eq!(failure_status(&LlmApiFailure::from(error)), expected);
}

#[rstest]
#[case::guardrail(ProxyHookError::GuardrailRaised {
    message: "blocked".to_owned(),
    guardrail_name: Some("lakera".to_owned()),
    status: 422,
    blocked_content: true,
})]
#[case::rejected(ProxyHookError::RejectedRequest { message: "no".to_owned(), model: "m".to_owned() })]
#[case::provider(ProxyHookError::Provider { status: 429, message: "slow down".to_owned() })]
#[case::other(ProxyHookError::Other("hook broke".to_owned()))]
fn the_failure_callbacks_get_a_hook_error_back_as_raised(#[case] error: ProxyHookError) {
    assert_eq!(
        ProxyHookError::from(&LlmApiFailure::from(error.clone())),
        error
    );
}

#[test]
fn a_call_failure_with_a_status_reaches_the_failure_callbacks_as_a_provider_error() {
    let failure = LlmApiFailure::from(CallFailure {
        status: Some(429),
        message: "No deployments available".to_owned(),
        error_type: Some("rate_limit_error".to_owned()),
        param: None,
        headers: BTreeMap::new(),
        timeout: None,
        cooldown: None,
        provider_headers: None,
    });
    let expected = ProxyHookError::Provider {
        status: 429,
        message: "No deployments available".to_owned(),
    };
    assert_eq!(ProxyHookError::from(&failure), expected);
    let unknown = ProxyHookError::Other("boom".to_owned());
    assert_eq!(ProxyHookError::from(&other(plain(None, "boom"))), unknown);
}

#[test]
fn a_pre_call_failure_keeps_its_kind() {
    let refused = LlmApiFailure::from(PreCallFailure::Proxy(Box::new(exception(BTreeMap::new()))));
    assert!(matches!(refused, LlmApiFailure::Proxy(_)));
    let http = LlmApiFailure::from(PreCallFailure::Http {
        status: 413,
        detail: JsonValue::from("too large"),
    });
    assert_eq!(failure_status(&http), Some(413));
    assert!(matches!(http, LlmApiFailure::Http { .. }));
}

#[test]
fn a_raised_failure_is_a_plain_failure_with_its_status_and_text() {
    let failure = LlmApiFailure::from(Raised {
        status: Some(418),
        message: "boom".to_owned(),
    });
    let LlmApiFailure::Other(plain) = failure else {
        panic!("a raised failure is no plain failure");
    };
    assert_eq!(plain.status, Some(418));
    assert_eq!(plain.message, "boom");
}
