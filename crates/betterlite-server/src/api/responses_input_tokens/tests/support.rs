use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::Json;
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::Request;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType, Role};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_body::JsonObject as RequestBodyJson;
use betterlite_core::api::request_body::{ParsedBody, RequestBodyInput};
use betterlite_core::shadow_requests::surfaces::environment::empty_cache;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use chrono::DateTime;
use indexmap::IndexMap;
use serde_json::from_str;
use tower::ServiceExt as _;

use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::responses_input_tokens::ports::{
    Authentication, CompactCall, CompactProcessing, InputTokensCounter, ResponsesInputTokensState,
};
use crate::api::responses_input_tokens::routes as adapter_routes;
use crate::auth::auth_identity::AuthContext;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::{PreCall, PreCallInput, PreCallOutput};
use crate::utility_routes::{TokenCountRequest, TokenCountResponse, UtilityRouteError};

pub(super) const VERSION: &str = "1.0.0-test";
pub(super) const COMPACT_BODY: &str = r#"{"model":"gpt-4o","input":"Hello"}"#;
pub(super) const COMPACT_REPLY: &str = r#"{"object":"response.compaction","output":[]}"#;
pub(super) const HANDLED: &str = r#"{"detail":"handled by the exception port"}"#;
pub(super) const MISSING_KEY: &str = r#"{"error":{"message":"Authentication Error, No api key passed in.","type":"auth_error","param":"None","code":"401"}}"#;
pub(super) const MISSING_MODEL: &str = r#"{"error":{"message":"Missing required parameter: 'model'.","type":"invalid_request_error","param":"model","code":"missing_required_parameter"}}"#;
pub(super) const MISSING_INPUT: &str = r#"{"error":{"message":"Missing required parameter: 'input'.","type":"invalid_request_error","param":"input","code":"missing_required_parameter"}}"#;
pub(super) const EMPTY_INPUT: &str = r#"{"error":{"message":"One of \"input\" or \"previous_response_id\" or 'prompt' or 'conversation' must be provided.","type":"invalid_request_error","param":null,"code":"missing_required_parameter"}}"#;

pub(super) struct Harness {
    pub(super) router: Router,
    pub(super) pre_call: Arc<FakePreCall>,
    pub(super) compact: Arc<FakeCompact>,
    pub(super) counter: Arc<FakeCounter>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CompactAnswer {
    Reply,
    Failure(PreCallFailure),
}

pub(super) fn required() -> Harness {
    harness_with(
        Authentication::Required,
        FakePreCall::passing(),
        FakeCompact::new(CompactAnswer::Reply),
        FakeCounter::answering(7),
    )
}

pub(super) fn harness_with(
    authentication: Authentication,
    pre_call: Arc<FakePreCall>,
    compact: Arc<FakeCompact>,
    counter: Arc<FakeCounter>,
) -> Harness {
    build(authentication, pre_call, compact, counter, Some(cache()))
}

pub(super) fn without_cache() -> Harness {
    build(
        Authentication::Required,
        FakePreCall::passing(),
        FakeCompact::new(CompactAnswer::Reply),
        FakeCounter::answering(7),
        None,
    )
}

fn cache() -> Arc<DualLocalCache> {
    Arc::new(empty_cache().unwrap())
}

fn build(
    authentication: Authentication,
    pre_call: Arc<FakePreCall>,
    compact: Arc<FakeCompact>,
    counter: Arc<FakeCounter>,
    cache: Option<Arc<DualLocalCache>>,
) -> Harness {
    let state = ResponsesInputTokensState {
        limits: ApiLimits::default(),
        request_body: RequestBodySettings::default(),
        authentication,
        version: VERSION.to_owned(),
        cache,
        pre_call: pre_call.clone(),
        compact: compact.clone(),
        counter: counter.clone(),
    };
    Harness {
        router: adapter_routes(Arc::new(state)),
        pre_call,
        compact,
        counter,
    }
}

pub(super) fn http_failure(status: u16) -> PreCallFailure {
    PreCallFailure::Http {
        status,
        detail: parsed(r#"{"detail":"busy"}"#),
    }
}

#[derive(Debug, Clone)]
pub(super) struct RecordedPreCall {
    pub(super) data: JsonMap,
    pub(super) route_type: RouteType,
    pub(super) model: Option<String>,
    pub(super) version: Option<String>,
    pub(super) path: String,
}

pub(super) struct FakePreCall {
    calls: Mutex<Vec<RecordedPreCall>>,
    failure: Mutex<Option<PreCallFailure>>,
}

impl FakePreCall {
    pub(super) fn passing() -> Arc<Self> {
        Self::new(None)
    }

    pub(super) fn failing(failure: PreCallFailure) -> Arc<Self> {
        Self::new(Some(failure))
    }

    fn new(failure: Option<PreCallFailure>) -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            failure: Mutex::new(failure),
        })
    }

    pub(super) fn calls(&self) -> Vec<RecordedPreCall> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl PreCall<MessagesKey> for FakePreCall {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, MessagesKey>,
    ) -> Result<PreCallOutput, PreCallError> {
        let path = input.request.uri.path().to_owned();
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(RecordedPreCall {
                data: input.data.clone(),
                route_type: input.route_type,
                model: input.model.map(str::to_owned),
                version: input.version.map(str::to_owned),
                path,
            });
        let data = input.data;
        if let Some(failure) = self
            .failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            return Err(PreCallError { failure, data });
        }
        Ok(PreCallOutput {
            data,
            logging: logging_state(),
        })
    }
}

#[derive(Debug, Clone)]
pub(super) struct RecordedCompact {
    pub(super) data: JsonMap,
    pub(super) route_type: RouteType,
    pub(super) model: Option<String>,
    pub(super) version: String,
    pub(super) path: String,
}

pub(super) struct FakeCompact {
    calls: Mutex<Vec<RecordedCompact>>,
    answer: CompactAnswer,
    exceptions: Mutex<Vec<PreCallFailure>>,
}

impl FakeCompact {
    pub(super) fn answering() -> Arc<Self> {
        Self::new(CompactAnswer::Reply)
    }

    pub(super) fn failing(failure: PreCallFailure) -> Arc<Self> {
        Self::new(CompactAnswer::Failure(failure))
    }

    fn new(answer: CompactAnswer) -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            answer,
            exceptions: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn calls(&self) -> Vec<RecordedCompact> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn exceptions(&self) -> Vec<PreCallFailure> {
        self.exceptions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl CompactProcessing for FakeCompact {
    async fn process(&self, call: CompactCall<'_>) -> Result<Response, PreCallFailure> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(RecordedCompact {
                data: call.data.clone(),
                route_type: call.route_type,
                model: call.model.map(str::to_owned),
                version: call.version.to_owned(),
                path: call.request.uri.path().to_owned(),
            });
        match &self.answer {
            CompactAnswer::Reply => {
                Ok((StatusCode::OK, Json(parsed(COMPACT_REPLY))).into_response())
            }
            CompactAnswer::Failure(failure) => Err(failure.clone()),
        }
    }

    async fn handle_exception(
        &self,
        failure: PreCallFailure,
        _data: &JsonMap,
        _key: &UserAPIKeyAuth,
    ) -> Response {
        self.exceptions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(failure);
        (StatusCode::BAD_GATEWAY, Json(parsed(HANDLED))).into_response()
    }
}

pub(super) struct RecordedCount {
    pub(super) request: TokenCountRequest,
    pub(super) call_endpoint: bool,
}

pub(super) struct FakeCounter {
    calls: Mutex<Vec<RecordedCount>>,
    answer: TokenCountResponse,
    failure: Mutex<Option<UtilityRouteError>>,
}

impl FakeCounter {
    pub(super) fn answering(total_tokens: i64) -> Arc<Self> {
        Self::new(total_token_response(total_tokens), None)
    }

    pub(super) fn failing(error: UtilityRouteError) -> Arc<Self> {
        Self::new(total_token_response(0), Some(error))
    }

    fn new(answer: TokenCountResponse, failure: Option<UtilityRouteError>) -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            answer,
            failure: Mutex::new(failure),
        })
    }

    pub(super) fn calls(&self) -> Vec<RecordedCount> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|call| RecordedCount {
                request: call.request.clone(),
                call_endpoint: call.call_endpoint,
            })
            .collect()
    }
}

#[async_trait]
impl InputTokensCounter for FakeCounter {
    async fn count(
        &self,
        request: &TokenCountRequest,
        call_endpoint: bool,
    ) -> Result<TokenCountResponse, UtilityRouteError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(RecordedCount {
                request: request.clone(),
                call_endpoint,
            });
        if let Some(error) = self
            .failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            return Err(error);
        }
        Ok(self.answer.clone())
    }
}

fn total_token_response(total_tokens: i64) -> TokenCountResponse {
    TokenCountResponse {
        total_tokens,
        request_model: "gpt-4o".to_owned(),
        model_used: "gpt-4o".to_owned(),
        tokenizer_type: "openai".to_owned(),
        original_response: None,
        error: false,
        error_message: None,
        status_code: Some(200),
    }
}

fn logging_init() -> LoggingInit {
    let start_time =
        DateTime::parse_from_rfc3339("2024-01-01T00:00:00+00:00").expect("a valid timestamp");
    LoggingInit {
        model: "fixture-model".to_owned(),
        call_type: "acompact_responses".to_owned(),
        start_time,
        litellm_call_id: "call-fixed".to_owned(),
        function_id: "function-1".to_owned(),
        messages: None,
        stream: Some(false),
        litellm_trace_id: Some("trace-1".to_owned()),
        kwargs: IndexMap::new(),
        litellm_params: IndexMap::new(),
        callback_dynamic_params: IndexMap::new(),
        trusted_callback_vars: Vec::new(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    }
}

fn logging_state() -> LoggingState {
    let redactor = Redactor::new(16).expect("a valid redactor");
    let mut correlation = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut correlation,
        settings: CorrelationSettings::default(),
    };
    LoggingState::new(
        logging_init(),
        setup,
        &redactor,
        || "generated-trace".to_owned(),
        || Duration::ZERO,
    )
    .expect("a valid logging state")
}

pub(super) fn auth_context() -> AuthContext {
    AuthContext {
        principal: Principal {
            principal_type: PrincipalType::Human,
            subject: "oracle-user".to_owned(),
            issuer: None,
            audience: Vec::new(),
            user: None,
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles: vec![Role::PlatformAdmin],
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key: SourceKey::default(),
        },
    }
}

pub(super) fn post(path: &str, body: &str) -> Request<Body> {
    request("POST", path, body, true)
}

pub(super) fn get(path: &str) -> Request<Body> {
    request("GET", path, "", true)
}

pub(super) fn unauthenticated(path: &str, body: &str) -> Request<Body> {
    request("POST", path, body, false)
}

pub(super) fn with_key_header(path: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/json")
        .header("authorization", "Bearer sk-invalid")
        .body(Body::from(body.to_owned()))
        .unwrap()
}

fn request(method: &str, path: &str, body: &str, authenticated: bool) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    if authenticated {
        builder = builder.extension(auth_context());
    }
    builder.body(Body::from(body.to_owned())).unwrap()
}

pub(super) fn cached_post(path: &str, stream_body: &str, cached: &str) -> Request<Body> {
    let input = RequestBodyInput {
        method: "POST".to_owned(),
        route_path: path.to_owned(),
        headers: BTreeMap::new(),
        query_params: BTreeMap::new(),
        body: stream_body.as_bytes().to_vec(),
        client_requested_model: None,
        cached_body: Some(ParsedBody::from_client_body(object(cached))),
        form_fields: None,
    };
    let mut request = post(path, stream_body);
    request.extensions_mut().insert(input);
    request
}

pub(super) async fn call(router: &Router, request: Request<Body>) -> (StatusCode, Bytes) {
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, body)
}

pub(super) fn body_json(body: &Bytes) -> JsonValue {
    serde_json::from_slice(body).unwrap()
}

pub(super) fn parsed(text: &str) -> JsonValue {
    from_str(text).unwrap()
}

pub(super) fn object(text: &str) -> RequestBodyJson {
    from_str(text).unwrap()
}

pub(super) fn as_json<T: serde::Serialize>(value: &T) -> JsonValue {
    serde_json::to_value(value).unwrap()
}

pub(super) fn assert_conversion_error(body: &JsonValue) {
    let error = &body["error"];
    assert_eq!(error["type"].as_str(), Some("invalid_request_error"));
    assert!(error["param"].is_null());
    assert!(error["code"].is_null());
    let message = error["message"].as_str().unwrap();
    assert!(message.starts_with("Invalid request for token counting: "));
}

pub(super) fn assert_single_pre_call(pre_call: &FakePreCall, path: &str) {
    let calls = pre_call.calls();
    assert_eq!(calls.len(), 1);
    let call = &calls[0];
    assert_eq!(call.route_type, RouteType::CompactResponses);
    assert_eq!(call.model, None);
    assert_eq!(call.version.as_deref(), Some(VERSION));
    assert_eq!(call.path, path);
    assert_eq!(JsonValue::Object(call.data.clone()), parsed(COMPACT_BODY));
}

pub(super) fn assert_single_compact(compact: &FakeCompact, path: &str) {
    let calls = compact.calls();
    assert_eq!(calls.len(), 1);
    let call = &calls[0];
    assert_eq!(call.route_type, RouteType::CompactResponses);
    assert_eq!(call.model, None);
    assert_eq!(call.version, VERSION);
    assert_eq!(call.path, path);
    assert_eq!(JsonValue::Object(call.data.clone()), parsed(COMPACT_BODY));
}
