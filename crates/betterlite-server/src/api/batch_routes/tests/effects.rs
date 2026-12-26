use super::{
    BATCH, MODEL, answer_of, assert_error, fallback_server, models, routed_state, seen_lines, send,
    upstream,
};
use crate::api::batch_create_route::tests::Seen;
use crate::failure_hook::hook::FailureHookInput;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::proxy_logging::ports::{
    DuringCall, HeadersCall, PreCall, ProxyHooks, RequestStatusWriter, SuccessCall,
};
use crate::proxy_logging::state::callbacks::{
    install_hooks_service, install_request_status_writer,
};
use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::future::BoxFuture;
use rstest::rstest;
use std::collections::BTreeMap;
use std::future::ready;
use std::sync::Arc;

struct Recorder {
    events: Seen,
    reject: bool,
    expected_batch: Option<&'static str>,
}
impl ProxyHooks for Recorder {
    fn pre_call_hook<'call>(
        &'call self,
        call: PreCall<'call>,
    ) -> BoxFuture<'call, Result<Option<JsonMap>, ProxyHookError>> {
        Box::pin(async move { Ok(call.data) })
    }
    fn during_call_hook<'call>(
        &'call self,
        _call: DuringCall<'call>,
    ) -> BoxFuture<'call, Result<(), ProxyHookError>> {
        Box::pin(async { Ok(()) })
    }
    fn post_call_success_hook<'call>(
        &'call self,
        call: SuccessCall<'call>,
    ) -> BoxFuture<'call, Result<JsonValue, ProxyHookError>> {
        Box::pin(async move {
            assert_eq!(call.response["status"], "cancelling");
            assert_eq!(
                call.data.get("batch_id").and_then(JsonValue::as_str),
                self.expected_batch
            );
            assert!(!call.data.contains_key("api_key"));
            assert!(!call.data.contains_key("custom_llm_provider"));
            self.events.lock().unwrap().push(String::from("success"));
            call.data.remove("litellm_call_id");
            if self.reject {
                return Err(ProxyHookError::Other("hook failed".to_owned()));
            }
            Ok(JsonValue::Null)
        })
    }
    fn post_call_failure_hook<'call>(
        &'call self,
        input: FailureHookInput<'call>,
    ) -> BoxFuture<'call, Option<HttpException>> {
        let ProxyHookError::Other(message) = input.error else {
            panic!("expected the original success-hook error")
        };
        assert!(message.contains("hook failed"));
        self.events.lock().unwrap().push(String::from("failure"));
        input.request_data.insert(
            String::from("litellm_call_id"),
            JsonValue::String(String::from("after-failure")),
        );
        Box::pin(ready(None))
    }
    fn post_call_response_headers_hook<'call>(
        &'call self,
        _call: HeadersCall<'call>,
    ) -> BoxFuture<'call, BTreeMap<String, String>> {
        Box::pin(async { BTreeMap::new() })
    }
    fn set_prompt_templates(&self, _templates: Arc<dyn PromptTemplates>) {}
}
impl RequestStatusWriter for Recorder {
    fn update_request_status<'call>(
        &'call self,
        call_id: &'call str,
        status: RequestStatus,
    ) -> BoxFuture<'call, ()> {
        Box::pin(async move {
            assert_eq!(status, RequestStatus::Success);
            assert!(call_id.is_empty());
            self.events.lock().unwrap().push(String::from("status"));
        })
    }
}

#[rstest]
#[case::null(false)]
#[case::reject(true)]
#[tokio::test]
async fn cancellation_effect_order(#[case] reject: bool) {
    let (base, events, _tasks) = upstream(StatusCode::OK, BATCH).await;
    let server = fallback_server(&base);
    let recorder = Arc::new(Recorder {
        events: Arc::clone(&events),
        reject,
        expected_batch: None,
    });
    let hooks = Arc::clone(&recorder);
    install_hooks_service(&server.shared.proxy_logging, hooks);
    install_request_status_writer(&server.shared.proxy_logging, recorder);
    let response = send(
        server,
        "/batches/batch_a/cancel",
        r#"{"custom_llm_provider":"openai"}"#,
        "",
    )
    .await;
    let remote = "POST /v1/batches/batch_a/cancel Bearer sk-env";
    if reject {
        assert_eq!(
            response.headers().get("x-litellm-call-id").unwrap(),
            "after-failure"
        );
        assert_error(
            response,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_server_error",
        )
        .await;
        assert_eq!(seen_lines(&events), [remote, "success", "failure"]);
    } else {
        assert_eq!(answer_of(response).await, (StatusCode::OK, JsonValue::Null));
        tokio::task::yield_now().await;
        assert_eq!(seen_lines(&events), [remote, "success", "status"]);
    }
}

#[tokio::test]
async fn embedded_secret_stays_private() {
    let (base, events, _tasks) = upstream(StatusCode::OK, BATCH).await;
    let server = routed_state(&models(&base));
    let recorder = Arc::new(Recorder {
        events: Arc::clone(&events),
        reject: false,
        expected_batch: Some("batch_a"),
    });
    install_hooks_service(&server.shared.proxy_logging, recorder);
    let response = send(server, &format!("/batches/{MODEL}/cancel"), "", "").await;
    assert_eq!(answer_of(response).await, (StatusCode::OK, JsonValue::Null));
    assert_eq!(
        seen_lines(&events),
        ["POST /v1/batches/batch_a/cancel Bearer sk-model", "success"]
    );
}
