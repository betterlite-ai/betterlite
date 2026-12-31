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
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_server_passthrough::passthrough_processor::{PassthroughCall, PassthroughProcessor};
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;

use super::{
    AGENT_ENDPOINT, AGENT_RUNTIME_SETTING, Detail, MASTER, MASTER_KEY, OPERATION_PATH,
    STREAM_MEMBER, booted, call, detail, loaded,
};
use crate::api::llm_api_exception::{LlmApiAnswer, StatusAnswer};
use crate::api::proxy_endpoint_support::ModelNameCatalog as _;
use crate::app::edge::layers::error_map::ProxyFailure;
use crate::app::pass_through::routes::aws_speech::adapters::{
    Answered, AnsweredProcessor, RouterCatalog,
};
use crate::app::pass_through::routes::aws_speech::caller_filters;
use crate::bedrock_llm_route::BedrockRouter;
use crate::passthrough_route_helpers::models::RouterModels as _;
use crate::proxy_router::handle::RouterHandle;
use crate::proxy_router::tests::{load_config, router_from_config};
use crate::router_views::RouterViews;
use crate::routes::tests::{executor_and_shared, state_for};
use crate::state::ServerState;
use crate::virtual_key_auth::ports::{CustomAuth, CustomRequest};

const FILTERED: &str = "general_settings:
  master_key: sk-aws-routes-master
  litellm_key_header_name: X-Registration-Key
  pass_through_endpoints:
    - path: /registration-declared
      target: http://127.0.0.1:9/declared
      headers:
        litellm_user_api_key: x-endpoint-key
        Authorization: Bearer sk-endpoint-upstream-secret
    - path: /registration-bare
      target: http://127.0.0.1:9/bare
    - path: /registration-secret-only
      target: http://127.0.0.1:9/secret
      headers:
        Authorization: Bearer sk-endpoint-upstream-secret
";

#[tokio::test]
async fn only_comprehend_asks_for_fallback_regions() {
    let reader = Arc::new(RecordingReader::default());
    let names = ["AWS_REGION_NAME", "AWS_REGION", "AWS_DEFAULT_REGION"];
    let hosted = Vec::from(names.map(str::to_owned));
    let config = loaded(&format!("{MASTER}  {AGENT_RUNTIME_SETTING}: true\n"));
    let (executor, mut shared) = executor_and_shared(&config, BTreeMap::new(), None);
    shared.live_secrets = live_with_reader(Arc::clone(&reader), Some(hosted), Arc::default());
    let state = ServerState::new(&config, Arc::new(executor), Arc::new(shared));
    let app = booted(&Arc::new(state));
    reader.reads.lock().unwrap().clear();
    let agent = call(app.clone(), "POST", AGENT_ENDPOINT, None, "{}").await;
    assert_eq!(agent.status, StatusCode::FORBIDDEN);
    assert_eq!(*reader.reads.lock().unwrap(), ["AWS_REGION_NAME"]);
    reader.reads.lock().unwrap().clear();
    reader
        .answers
        .lock()
        .unwrap()
        .insert("AWS_DEFAULT_REGION".to_owned(), "us-east-1".to_owned());
    let operation = call(app, "POST", OPERATION_PATH, None, r#"{"stream":false}"#).await;
    assert_eq!(detail(&operation), STREAM_MEMBER);
    assert_eq!(*reader.reads.lock().unwrap(), names);
}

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
    // the filter reads only the caller-key name, so a declared upstream secret is never copied
    assert_eq!(filters.endpoint_headers, vec![declared]);
}

#[tokio::test]
async fn caller_filters_stay_empty_without_settings() {
    let filters = caller_filters(&state_for(&loaded("{}")));
    assert!(filters.master_key.is_none());
    assert!(filters.litellm_key_header_name.is_none());
    assert!(filters.endpoint_headers.is_empty());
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
