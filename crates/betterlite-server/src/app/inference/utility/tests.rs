#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{Method, Request, StatusCode};
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_config::loader::ConfigLoader;
use futures_util::future::BoxFuture;
use rstest::rstest;
use tower::ServiceExt as _;

use crate::app::inference::router_completion::tests::install_router;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HeaderHooks, HookOverrides, PostCallHooks, ProxyCallback,
    ProxyCallbackSource, RequestHooks, StreamingHooks,
};
use crate::proxy_logging::state::callbacks::add_proxy_callbacks;
use crate::routes::tests::router;
use crate::routes::tests::state_for;
use crate::state::ServerState;

const CONFIG: &str = "
general_settings:
  master_key: sk-utils-master
model_list:
  - {model_name: gpt-4o, litellm_params: {model: openai/gpt-4o}}
  - {model_name: private, litellm_params: {model: openai/gpt-4o-mini}}
  - {model_name: nickname, litellm_params: {model: openai/gpt-4o-mini}}
router_settings:
  model_group_alias:
    nickname: {model: private, hidden: false}
";
const PARAMS: &str = "/utils/supported_openai_params?model=gpt-4o";
const INFO: &str = "/utils/model_info?model=gpt-4o&custom_llm_provider=openai";
const COUNT: &str = "/utils/token_counter";
const TRANSFORM: &str = "/utils/transform_request";
const CHAT: &str = r#"{
    "call_type":"completion",
    "request_body":{
        "model":"openai/gpt-oss-20b",
        "custom_llm_provider":"groq",
        "messages":[{"role":"user","content":"Say hello."}],
        "stream":true
    }
}"#;
const MASTER: &str = "Bearer sk-utils-master";

fn configured() -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(CONFIG)
    .unwrap();
    state_for(&config)
}

#[rstest]
#[case::params(Method::GET, PARAMS, "", r#""temperature""#)]
#[case::info(Method::GET, INFO, "", r#""input_cost_per_token""#)]
#[case::count(
    Method::POST,
    COUNT,
    r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hello"}]}"#,
    r#""tokenizer_type":"openai_tokenizer""#
)]
#[case::transform(Method::POST, TRANSFORM, CHAT, r#""model":"openai/gpt-oss-20b""#)]
#[tokio::test]
async fn mounted_utils_require_key(
    #[case] method: Method,
    #[case] path: &str,
    #[case] body: &'static str,
    #[case] expected: &str,
) {
    let application = router(configured(), Router::new(), Router::new());
    let request = || {
        Request::builder()
            .method(method.clone())
            .uri(path)
            .header(CONTENT_TYPE, "application/json")
    };
    let denied = application
        .clone()
        .oneshot(request().body(Body::from(body)).unwrap())
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    let response = application
        .oneshot(
            request()
                .header(AUTHORIZATION, MASTER)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    let text = str::from_utf8(&bytes).unwrap();
    assert!(text.contains(expected), "{text}");
}

#[derive(Clone, Copy)]
enum Filter {
    HidePrivate,
    Fail,
}

impl ProxyCallbackSource for Filter {
    fn callbacks(&self) -> BoxFuture<'_, Vec<Arc<dyn ProxyCallback>>> {
        let callback: Arc<dyn ProxyCallback> = Arc::new(*self);
        Box::pin(async move { vec![callback] })
    }
}

#[async_trait]
impl ProxyCallback for Filter {
    fn overrides(&self) -> HookOverrides {
        HookOverrides {
            filter_listed_models: true,
            apply_guardrail: false,
            request: RequestHooks::default(),
            headers: HeaderHooks::default(),
            post_call: PostCallHooks::default(),
            streaming: StreamingHooks::default(),
        }
    }

    fn class_name(&self) -> &'static str {
        "ListingFilter"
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

    async fn filter_listed_models(
        &self,
        auth: &UserAPIKeyAuth,
        mut model_names: Vec<String>,
    ) -> Result<Vec<String>, ProxyHookError> {
        assert!(user_api_key_has_admin_view(auth));
        assert_eq!(model_names, ["gpt-4o", "private", "nickname"]);
        match self {
            Self::HidePrivate => {
                model_names.retain(|name| name != "private");
                Ok(model_names)
            }
            Self::Fail => Err(ProxyHookError::Other("filter failed".to_owned())),
        }
    }
}

async fn filtered(path: &str, filter: Filter) -> (StatusCode, String) {
    let state = configured();
    assert!(install_router(&state, false));
    let application = router(Arc::clone(&state), Router::new(), Router::new());
    add_proxy_callbacks(&state.shared.proxy_logging, Arc::new(filter));
    let request = Request::get(path)
        .header(AUTHORIZATION, MASTER)
        .body(Body::empty())
        .unwrap();
    let response = application.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[rstest]
#[case::caller("/v1/models")]
#[case::expanded("/models?scope=expand")]
#[tokio::test]
async fn hides_target_and_alias(#[case] path: &str) {
    let (status, body) = filtered(path, Filter::HidePrivate).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        concat!(
            r#"{"data":[{"id":"gpt-4o","object":"model","created":1677610602,"owned_by":"openai","#,
            r#""mode":"chat","max_input_tokens":128000,"max_output_tokens":16384}],"object":"list"}"#
        )
    );
}

#[tokio::test]
async fn filter_failure_stops_listing() {
    let (status, body) = filtered("/v1/models", Filter::Fail).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body.contains("ListingFilter.async_filter_listed_models"));
    assert!(body.contains(r#""type":"internal_server_error""#));
    assert!(body.contains(r#""code":"500""#));
    assert!(body.contains(r#""param":null"#));
    assert!(!body.contains("private"));
}
