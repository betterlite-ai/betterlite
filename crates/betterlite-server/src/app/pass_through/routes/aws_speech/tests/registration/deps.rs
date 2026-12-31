use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::dev_auth_mode::AuthModeSwitch;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_server_passthrough::passthrough_processor::{PassthroughCall, PassthroughProcessor};
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use serde_json::Number;

use super::{AGENT_RUNTIME_SETTING, Detail, MASTER, MASTER_KEY, loaded};
use crate::api::llm_api_exception::{LlmApiAnswer, StatusAnswer};
use crate::api::proxy_endpoint_support::ModelNameCatalog as _;
use crate::app::edge::layers::error_map::ProxyFailure;
use crate::app::pass_through::routes::aws_speech::adapters::{
    Answered, AnsweredProcessor, RouterCatalog,
};
use crate::app::pass_through::routes::aws_speech::{agent_runtime_settings, caller_filters};
use crate::bedrock_llm_route::BedrockRouter;
use crate::passthrough_route_helpers::models::RouterModels as _;
use crate::proxy_router::handle::RouterHandle;
use crate::proxy_router::tests::{load_config, router_from_config};
use crate::router_views::RouterViews;
use crate::routes::tests::state_for;
use crate::virtual_key_auth::ports::{CustomAuth, CustomRequest};

const FILTERED: &str = "general_settings:
  master_key: sk-aws-routes-master
  litellm_key_header_name: X-Registration-Key
  pass_through_endpoints:
    - path: /registration-declared
      target: http://127.0.0.1:9/declared
      headers:
        litellm_user_api_key: x-endpoint-key
    - path: /registration-bare
      target: http://127.0.0.1:9/bare
";

struct AnyCaller;

#[async_trait]
impl CustomAuth for AnyCaller {
    async fn authenticate(&self, _request: CustomRequest<'_>) -> Result<JsonData, AuthFailure> {
        Ok(JsonData::Object(BTreeMap::new()))
    }
}

#[tokio::test]
async fn caller_filters_carry_every_secret_the_proxy_knows() {
    let mut state = state_for(&loaded(FILTERED));
    let held = Arc::get_mut(&mut state).unwrap();
    held.auth_backend_dispatch
        .settings
        .flags
        .enable_oauth2_proxy_auth = AuthModeSwitch(true);
    held.virtual_key_auth.custom = Some(Arc::new(AnyCaller));
    let filters = caller_filters(&state);
    let master = filters
        .master_key
        .as_ref()
        .map(|key| key.expose_secret().to_owned());
    assert_eq!(master.as_deref(), Some(MASTER_KEY));
    assert_eq!(
        filters.litellm_key_header_name.as_deref(),
        Some("X-Registration-Key")
    );
    assert!(filters.auth_mode.enable_oauth2_proxy_auth.0);
    assert!(!filters.auth_mode.enable_jwt_auth.0);
    assert!(filters.custom_auth_configured);
    let declared = IndexMap::from([(
        "litellm_user_api_key".to_owned(),
        Json::Text("x-endpoint-key".to_owned()),
    )]);
    assert_eq!(filters.endpoint_headers, vec![declared]);
}

#[tokio::test]
async fn caller_filters_stay_empty_without_settings() {
    let filters = caller_filters(&state_for(&loaded("{}")));
    assert!(filters.master_key.is_none());
    assert!(filters.litellm_key_header_name.is_none());
    assert!(filters.endpoint_headers.is_empty());
}

#[rstest]
#[case::flag_on(Some(ConfigValue::Bool(true)), Some(JsonValue::Bool(true)))]
#[case::flag_off(Some(ConfigValue::Bool(false)), Some(JsonValue::Bool(false)))]
#[case::text(
    Some(ConfigValue::Text("TRUE".to_owned())),
    Some(JsonValue::String("TRUE".to_owned()))
)]
#[case::number(Some(ConfigValue::Number(Number::from(1_u8))), None)]
#[case::absent(None, None)]
fn agent_runtime_settings_keep_a_bool_or_a_string(
    #[case] setting: Option<ConfigValue>,
    #[case] expected: Option<JsonValue>,
) {
    let mut config = loaded(MASTER);
    if let Some(value) = setting {
        config
            .document
            .general_settings
            .insert(AGENT_RUNTIME_SETTING.to_owned(), value);
    }
    let settings = agent_runtime_settings(&config);
    assert_eq!(settings.get(AGENT_RUNTIME_SETTING), expected.as_ref());
    assert!(settings.len() <= 1);
}

#[test]
fn the_router_catalog_reads_the_router_installed_later() {
    let handle = Arc::new(RouterHandle::default());
    let catalog = RouterCatalog {
        views: Arc::new(RouterViews {
            handle: Arc::clone(&handle),
        }),
    };
    assert!(catalog.model_names().unwrap().is_empty());
    assert!(catalog.group_deployments("chat").unwrap().is_empty());
    assert!(handle.install(router_from_config(&load_config(), false)));
    let router = handle.get().unwrap();
    let snapshot = router.catalog_snapshot();
    let indexes = router.indexes_snapshot();
    let queries = router.catalog_queries(&snapshot, &indexes);
    let names = catalog.model_names().unwrap();
    assert!(names.contains(&String::from("chat")));
    assert_eq!(names, queries.lookup.get_model_names(None).unwrap());
    let deployments = catalog.group_deployments("chat").unwrap();
    assert!(!deployments.is_empty());
    let expected = queries.lookup.get_model_list(Some("chat"), None).unwrap();
    assert_eq!(deployments, expected);
    assert!(catalog.group_deployments("missing").unwrap().is_empty());
}

struct Scripted(Result<StatusCode, LlmApiAnswer>);

#[async_trait]
impl PassthroughProcessor<UserAPIKeyAuth, Arc<dyn BedrockRouter>> for Scripted {
    type Error = LlmApiAnswer;

    async fn process_passthrough(
        &self,
        _call: PassthroughCall<UserAPIKeyAuth, Arc<dyn BedrockRouter>>,
    ) -> Result<Response, LlmApiAnswer> {
        let status = self.0.clone()?;
        Ok((status, Body::from("processed")).into_response())
    }
}

fn passthrough_call() -> PassthroughCall<UserAPIKeyAuth, Arc<dyn BedrockRouter>> {
    PassthroughCall {
        record: IndexMap::new(),
        request: Request::new(()).into_parts().0,
        response_headers: HeaderMap::new(),
        key: UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap(),
        router: None,
        model: None,
    }
}

fn teapot() -> LlmApiAnswer {
    LlmApiAnswer::Status(StatusAnswer {
        status: 418,
        detail: JsonValue::String("short and stout".to_owned()),
        headers: BTreeMap::new(),
    })
}

#[tokio::test]
async fn the_processor_answers_what_the_pipeline_answers() {
    let accepted = AnsweredProcessor {
        processor: Arc::new(Scripted(Ok(StatusCode::ACCEPTED))),
    };
    let reply = accepted.process_passthrough(passthrough_call()).await;
    assert_eq!(reply.unwrap().status(), StatusCode::ACCEPTED);
    let raising = AnsweredProcessor {
        processor: Arc::new(Scripted(Err(teapot()))),
    };
    let raised = raising.process_passthrough(passthrough_call()).await;
    assert_eq!(raised.unwrap_err().0, teapot());
}

#[tokio::test]
async fn a_raised_http_exception_answers_its_status_and_detail() {
    let response = Answered(teapot()).into_response();
    assert_eq!(response.status(), StatusCode::IM_A_TEAPOT);
    assert!(response.extensions().get::<ProxyFailure>().is_none());
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let answer: Detail = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(answer.detail, "short and stout");
}

#[test]
fn a_raised_proxy_exception_is_left_for_the_edge_handler() {
    let exception = ProxyException::new(ProxyExceptionInit {
        message: "slow down".to_owned(),
        error_type: "rate_limit_error".to_owned(),
        param: None,
        code: ExceptionCode::Status(429),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    let response = Answered(LlmApiAnswer::Proxy(Box::new(exception.clone()))).into_response();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let carried = response.extensions().get::<ProxyFailure>().unwrap();
    assert_eq!(carried.0, exception);
}
