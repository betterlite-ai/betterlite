use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::http::{HeaderName, HeaderValue, Method, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object;
use futures_util::future::BoxFuture;
use rstest::rstest;

use super::super::{ITEM, RESULT, finish, provider, request};
use crate::failure_hook::hook::FailureHookInput;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::proxy_logging::ports::{DuringCall, HeadersCall, PreCall, ProxyHooks, SuccessCall};
use crate::proxy_logging::state::callbacks::install_hooks_service;

#[derive(Default)]
struct HeaderProbe {
    failures: Mutex<Vec<ProxyHookError>>,
}

impl ProxyHooks for HeaderProbe {
    fn pre_call_hook<'call>(
        &'call self,
        call: PreCall<'call>,
    ) -> BoxFuture<'call, Result<Option<Object>, ProxyHookError>> {
        Box::pin(async move { Ok(call.data) })
    }

    fn during_call_hook<'call>(
        &'call self,
        call: DuringCall<'call>,
    ) -> BoxFuture<'call, Result<(), ProxyHookError>> {
        let recorded = r#"{
            "proxy_server_request": {"headers": {"x-source": "snapshot"}},
            "litellm_metadata": {"standard_logging_guardrail_information": [{"guardrail_cost": 0.25}]}
        }"#;
        call.data
            .extend(serde_json::from_str::<Object>(recorded).unwrap());
        Box::pin(async { Ok(()) })
    }

    fn post_call_success_hook<'call>(
        &'call self,
        call: SuccessCall<'call>,
    ) -> BoxFuture<'call, Result<JsonValue, ProxyHookError>> {
        Box::pin(async move { Ok(call.response) })
    }

    fn post_call_failure_hook<'call>(
        &'call self,
        input: FailureHookInput<'call>,
    ) -> BoxFuture<'call, Option<HttpException>> {
        self.failures.lock().unwrap().push(input.error.clone());
        Box::pin(async { None })
    }

    fn post_call_response_headers_hook<'call>(
        &'call self,
        call: HeadersCall<'call>,
    ) -> BoxFuture<'call, BTreeMap<String, String>> {
        let source = call.request_headers.unwrap()["x-source"].clone();
        Box::pin(async move { BTreeMap::from([("x-hook-source".to_owned(), source)]) })
    }

    fn set_prompt_templates(&self, _templates: Arc<dyn PromptTemplates>) {}
}

#[rstest]
#[case::success("200 OK", RESULT, StatusCode::OK, "inbound")]
// B9370 passes GET responses through to the Eval decoder even on a 404.
#[case::failure(
    "404 Not Found",
    r#"{"error":{"message":"missing"}}"#,
    StatusCode::INTERNAL_SERVER_ERROR,
    "snapshot"
)]
#[tokio::test]
async fn callback_header_source(
    #[case] status: &str,
    #[case] body: &str,
    #[case] expected: StatusCode,
    #[case] source: &str,
) {
    let (app, server) = provider(status, body);
    let probe = Arc::new(HeaderProbe::default());
    install_hooks_service(&app.logging, Arc::<HeaderProbe>::clone(&probe));
    let mut incoming = request(Method::GET, ITEM, "");
    incoming.headers_mut().append(
        "X-Source".parse::<HeaderName>().unwrap(),
        HeaderValue::from_static("inbound"),
    );
    incoming
        .headers_mut()
        .append("x-source", HeaderValue::from_static("second"));
    let response = app.send(incoming, expected).await;
    assert_eq!(response.headers()["x-hook-source"], source);
    if expected == StatusCode::OK {
        assert!(probe.failures.lock().unwrap().is_empty());
        assert_eq!(response.headers()["x-litellm-response-cost"], "0.25");
    } else {
        assert!(matches!(
            probe.failures.lock().unwrap().as_slice(),
            [ProxyHookError::Other(message)] if message.contains("the eval reply does not match its model")
        ));
    }
    assert_eq!(
        finish(server).await.line,
        "GET /account/v1/evals/ev-1 HTTP/1.1"
    );
}
