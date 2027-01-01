use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_core::api::passthrough_call::PassthroughCallError;
use betterlite_core::api::user_router_ports::UserConfigRefusal;
use betterlite_core::dispatch::llm_passthrough::error::{LlmPassthroughError, ModelBlockedError};
use betterlite_error::proxy_model_not_found::ProxyModelNotFoundError;
use betterlite_openai::error::{ProviderError, ProviderErrorParts};
use betterlite_redact::secret::Redactor;
use betterlite_reporting::safe_proxy_config::ProxyConfigSnapshot;
use betterlite_server_passthrough::passthrough_processor::ExceptionMapper as _;
use bytes::Bytes;
use rstest::rstest;

use super::support::{budget_exception, key, object, value};
use crate::api::llm_api_exception::convert::Raised;
use crate::api::llm_api_exception::{
    FailureCall, LlmApiAnswer, LlmApiFailure, PlainFailure, handle_llm_api_exception,
};
use crate::api::proxy_diagnostics::BugReportNotices;
use crate::app::pass_through::llm_pipeline::errors::{
    FailureContext, PassthroughErrors, PassthroughFailure,
};
use crate::proxy_logging::testing::proxy_logging;

const REDACTOR_KEY_LENGTH: usize = 20;

fn notices() -> BugReportNotices {
    BugReportNotices {
        enabled: true,
        snapshot: ProxyConfigSnapshot::default(),
        dockerenv: PathBuf::from("/missing/dockerenv"),
    }
}

fn context() -> FailureContext {
    FailureContext {
        data: object(r#"{"model": "gpt-route", "stream": false}"#),
        call_id: Some("call-9".to_owned()),
        model_id: Some("model-9".to_owned()),
        version: Some("9.9.9".to_owned()),
    }
}

fn proxy_failure() -> LlmApiFailure {
    LlmApiFailure::from(budget_exception())
}

fn other(status: Option<u16>, message: &str) -> LlmApiFailure {
    LlmApiFailure::from(Raised {
        status,
        message: message.to_owned(),
    })
}

// the 400 a refused user_config answers, naming the field it read
fn named(message: &str, param: &str) -> LlmApiFailure {
    let mut plain = PlainFailure::from(Raised {
        status: Some(400),
        message: message.to_owned(),
    });
    plain.param = Some(param.to_owned());
    LlmApiFailure::Other(Box::new(plain))
}

#[rstest]
#[case::upstream(LlmApiFailure::Upstream {
    status: 429,
    body: Bytes::from_static(b"slow down"),
    headers: BTreeMap::from([("retry-after".to_owned(), "3".to_owned())]),
})]
#[case::http(LlmApiFailure::from((404, value(r#"{"error": "gone"}"#))))]
#[case::proxy(proxy_failure())]
#[case::other(other(Some(503), "busy"))]
#[tokio::test]
async fn errors_each_kind_answers_what_the_handler_answers(#[case] kind: LlmApiFailure) {
    let mapped_logging = proxy_logging().unwrap();
    let errors = PassthroughErrors {
        proxy_logging: Arc::clone(&mapped_logging.logging),
        notices: Arc::new(notices()),
        redactor: Redactor::new(REDACTOR_KEY_LENGTH).unwrap(),
    };
    let caller = key();
    let failure = PassthroughFailure {
        kind: kind.clone(),
        context: Box::new(context()),
    };
    let mapped = errors.handle_llm_api_exception(failure, &caller).await;
    let direct_logging = proxy_logging().unwrap();
    let redactor = Redactor::new(REDACTOR_KEY_LENGTH).unwrap();
    let direct_notices = notices();
    let call = FailureCall {
        key: &caller,
        data: context().data,
        call_id: Some("call-9"),
        model_id: Some("model-9"),
        version: Some("9.9.9"),
        redactor: &redactor,
        notices: &direct_notices,
        timing: DetailedTiming::default(),
        logging: None,
    };
    let direct = handle_llm_api_exception(kind, call, &direct_logging.logging).await;
    assert_eq!(mapped, direct);
    assert_eq!(mapped_logging.hooks.calls().failures, 1);
    assert_eq!(mapped_logging.hooks.calls().headers, 1);
}

#[tokio::test]
async fn errors_the_context_fills_the_failure_headers() {
    let harness = proxy_logging().unwrap();
    let errors = PassthroughErrors {
        proxy_logging: Arc::clone(&harness.logging),
        notices: Arc::new(notices()),
        redactor: Redactor::new(REDACTOR_KEY_LENGTH).unwrap(),
    };
    let failure = PassthroughFailure {
        kind: other(Some(400), "bad request"),
        context: Box::new(context()),
    };
    let LlmApiAnswer::Proxy(exception) = errors.handle_llm_api_exception(failure, &key()).await
    else {
        panic!("a plain failure with a status answers a ProxyException");
    };
    let header = |name: &str| exception.headers.get(name).map(String::as_str);
    assert_eq!(header("x-litellm-call-id"), Some("call-9"));
    assert_eq!(header("x-litellm-model-id"), Some("model-9"));
    assert_eq!(header("x-litellm-version"), Some("9.9.9"));
}

#[rstest]
#[case::blocked(
    LlmPassthroughError::Blocked(ModelBlockedError { model: "gpt-route".to_owned() }),
    other(Some(403), "litellm.PermissionDeniedError: Model is blocked")
)]
#[case::user_config_invalid(
    LlmPassthroughError::UserConfig(UserConfigRefusal::Invalid {
        message: "user_config may not set redis_url".to_owned(),
        param: Some("redis_url".to_owned()),
    }),
    named("user_config may not set redis_url", "redis_url")
)]
#[case::user_config_build(
    LlmPassthroughError::UserConfig(UserConfigRefusal::Build("the user router does not build".to_owned())),
    other(None, "the user router does not build")
)]
#[case::router_missing(
    LlmPassthroughError::RouterMissing,
    other(
        None,
        "the route chose the router, but the request carries no router port"
    )
)]
#[case::routing(
    LlmPassthroughError::Call(PassthroughCallError::Routing {
        status: 503,
        message: "no deployment".to_owned(),
    }),
    other(Some(503), "the pass-through call was refused with status 503: no deployment")
)]
#[case::provider_not_found(
    LlmPassthroughError::Call(PassthroughCallError::ProviderNotFound("acme".to_owned())),
    other(None, "Provider acme not found")
)]
fn errors_route_failures_keep_their_status(
    #[case] error: LlmPassthroughError,
    #[case] expected: LlmApiFailure,
) {
    assert_eq!(LlmApiFailure::from(error), expected);
}

#[test]
fn errors_an_unknown_model_is_the_http_failure_with_its_detail() {
    let not_found = ProxyModelNotFoundError::new("allm_passthrough_route", "gpt-missing", true);
    let detail = serde_json::to_value(&not_found.detail).unwrap();
    let mapped = LlmApiFailure::from(LlmPassthroughError::NotFound(not_found));
    assert_eq!(mapped, LlmApiFailure::from((400, detail)));
}

#[test]
fn errors_an_upstream_status_keeps_its_body_and_headers() {
    let error = LlmPassthroughError::Call(PassthroughCallError::UpstreamStatus {
        status: 429,
        headers: vec![("retry-after".to_owned(), "3".to_owned())],
        body: Bytes::from_static(b"slow down"),
    });
    let expected = LlmApiFailure::Upstream {
        status: 429,
        body: Bytes::from_static(b"slow down"),
        headers: BTreeMap::from([("retry-after".to_owned(), "3".to_owned())]),
    };
    assert_eq!(LlmApiFailure::from(error), expected);
}

#[test]
fn errors_a_provider_error_keeps_its_status_message_and_headers() {
    let provider = ProviderError::from(ProviderErrorParts {
        status_code: 401,
        message: "invalid api key".to_owned(),
        headers: Some(vec![("x-request-id".to_owned(), "r-1".to_owned())]),
        request: None,
        response: None,
        body: None,
        status_code_is_synthesized: false,
    });
    let mapped = LlmApiFailure::from(LlmPassthroughError::Call(PassthroughCallError::Mapped(
        Box::new(provider),
    )));
    let mut expected = PlainFailure::from(Raised {
        status: Some(401),
        message: "invalid api key".to_owned(),
    });
    expected.headers = BTreeMap::from([("x-request-id".to_owned(), "r-1".to_owned())]);
    assert_eq!(mapped, LlmApiFailure::Other(Box::new(expected)));
}
