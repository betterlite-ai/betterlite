use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::{Method, StatusCode};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_openai::openai_base_config::Object as JsonMap;
use rstest::rstest;

use super::{
    CallbackEntry, FakeProcessor, FakeReply, GuardrailCallback, HookOverrides, MODEL_BODY,
    ProxyCallback, ProxyHookError, Routed, managed_response_id, master_caller, master_config,
    no_cache_store, production_hooks, provider_request, read_state, router_for, send, state_for,
};
use crate::guardrails::callback_caps::traits::HeadersContext;

const DEPLOYMENT: &str = r#"{"model_id": "dep-read", "api_base": "https://read.example/v1"}"#;

// a response-headers callback that answers the deployment _build_litellm_call_info handed it
struct CallInfoHeaders;

#[async_trait]
impl ProxyCallback for CallInfoHeaders {
    fn overrides(&self) -> HookOverrides {
        let mut hooks = HookOverrides::default();
        hooks.headers.response_headers = true;
        hooks.headers.accepts_call_info = true;
        hooks
    }

    fn class_name(&self) -> &str {
        "CallInfoHeaders"
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        false
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        None
    }

    async fn response_headers(
        &self,
        _data: &JsonMap,
        _key: &UserAPIKeyAuth,
        _response: &JsonValue,
        context: &HeadersContext<'_>,
    ) -> Result<BTreeMap<String, String>, ProxyHookError> {
        let Some(info) = context.call_info else {
            return Ok(BTreeMap::new());
        };
        let fields = [
            ("x-call-info", Some("seen")),
            ("x-call-model-id", info.model_id.as_deref()),
            ("x-call-api-base", info.api_base.as_deref()),
        ];
        Ok(fields
            .into_iter()
            .filter_map(|(name, value)| Some((name.to_owned(), value?.to_owned())))
            .collect())
    }
}

// a ResponsesAPIResponse or DeleteResponseResult keeps its _hidden_params for the headers hook, and an input items dict carries none
#[rstest]
#[case::get(
    FakeReply::Get,
    Method::GET,
    "/v1/responses/MANAGED_ID",
    Some(("dep-read", "https://read.example/v1"))
)]
#[case::delete(
    FakeReply::Delete,
    Method::DELETE,
    "/v1/responses/MANAGED_ID",
    Some(("dep-read", "https://read.example/v1"))
)]
#[case::input_items(
    FakeReply::Items,
    Method::GET,
    "/v1/responses/resp_items/input_items",
    None
)]
#[tokio::test]
async fn read_hooks_headers_callbacks_read_the_deployment_unless_the_answer_is_an_items_page(
    #[case] reply: FakeReply,
    #[case] method: Method,
    #[case] route: &str,
    #[case] deployment: Option<(&str, &str)>,
) {
    let server = state_for(&master_config());
    let callback: Arc<dyn ProxyCallback> = Arc::new(CallInfoHeaders);
    production_hooks(&server, Vec::new(), vec![CallbackEntry::Built(callback)]).await;
    let routed = Routed {
        inner: FakeProcessor::new(reply),
        failure: None,
        hidden: serde_json::from_str(DEPLOYMENT).unwrap(),
    };
    let defaults = ModelDefaults::default();
    let (state, _recorder) = read_state(&server, defaults, Arc::new(routed), no_cache_store());
    let managed = managed_response_id(&server, &master_caller().principal, "resp_ok");
    let path = route.replace("MANAGED_ID", &managed);
    let request = provider_request(method, &path, MODEL_BODY, &master_caller(), "read-call");
    let answer = send(&router_for(state), request).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.header("x-call-info").as_deref(), Some("seen"));
    let model_id = answer.header("x-call-model-id");
    assert_eq!(model_id.as_deref(), deployment.map(|(id, _)| id));
    let api_base = answer.header("x-call-api-base");
    assert_eq!(api_base.as_deref(), deployment.map(|(_, base)| base));
}
