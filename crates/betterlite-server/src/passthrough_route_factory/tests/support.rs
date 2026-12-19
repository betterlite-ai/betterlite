use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::assistant_keepalive::PingSetting;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::passthrough_policies::query_merge::{QueryParameters, QueryValue};
use betterlite_openai::openai_base_config::Object as JsonMap;
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream::iter;
use http::request::Builder;
use indexmap::IndexMap;

use super::super::ports::{CompletionService, RouterFacts};
use super::super::testing::{HeaderCallRecord, Scripted, StubAdapter};
use super::super::{
    EndpointCall, EndpointDeps, EndpointKind, FactoryParts, PassThroughEndpoint,
    PassThroughRouteParams, create_endpoint,
};
use crate::pass_through_lifecycle::handler::{PassThroughReply, ReplyBody};
use crate::pass_through_lifecycle::request_prep::types::{IncomingRequest, PassThroughArgs};
use crate::pass_through_logging::byte_relay::RelayError;
use crate::pre_call::rewrites::CliOverrides;
use crate::proxy_config_state::state::ProxyConfigState;

pub(crate) const TARGET: &str = "https://upstream.example/v1";
pub(crate) const ADAPTER_TARGET: &str = "adapter.module.adapter";

pub(crate) fn key(fields: &str) -> UserAPIKeyAuth {
    let map: BTreeMap<String, JsonData> = serde_json::from_str(fields).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(map)).unwrap()
}

pub(crate) fn scripted() -> Arc<Scripted> {
    Arc::new(Scripted::default())
}

pub(crate) fn service(scripted: &Arc<Scripted>) -> CompletionService {
    let runtime = Arc::clone(scripted);
    CompletionService {
        runtime,
        general_settings: JsonMap::new(),
        proxy_config: Arc::new(ProxyConfigState::new(PathBuf::from("config.yaml"), false)),
        cli: CliOverrides::default(),
        user_model: None,
        version: None,
        model_alias_map: BTreeMap::new(),
    }
}

pub(crate) fn params(target: &str) -> PassThroughRouteParams {
    PassThroughRouteParams {
        endpoint: "/custom".to_owned(),
        target: target.to_owned(),
        custom_headers: HeaderMap::new(),
        forward_headers: None,
        merge_query_params: None,
        include_subpath: None,
        cost_per_request: None,
        custom_llm_provider: None,
        is_streaming_request: None,
        query_params: None,
        default_query_params: None,
        guardrails: None,
        config_file_path: None,
        timeout: None,
    }
}

pub(crate) fn endpoint(
    scripted: &Arc<Scripted>,
    service: CompletionService,
    params: PassThroughRouteParams,
    ping_interval_seconds: Option<PingSetting>,
) -> PassThroughEndpoint {
    let relay = Arc::clone(scripted);
    let adapters = Arc::clone(scripted);
    let sse = Arc::clone(scripted);
    create_endpoint(
        EndpointDeps {
            relay,
            parts: FactoryParts {
                completion: Arc::new(service),
                adapters,
                sse,
                ping_interval_seconds,
            },
        },
        params,
    )
}

pub(crate) fn router() -> RouterFacts {
    RouterFacts {
        model_names: Vec::new(),
        has_default_deployment: true,
        pattern_count: 0,
        deployment_names: Vec::new(),
    }
}

pub(crate) fn adapter_endpoint(scripted: &Arc<Scripted>) -> (PassThroughEndpoint, String) {
    scripted.state().router = Some(router());
    let service = service(scripted);
    adapter_endpoint_with(scripted, service, params(ADAPTER_TARGET))
}

pub(crate) fn adapter_endpoint_with(
    scripted: &Arc<Scripted>,
    service: CompletionService,
    params: PassThroughRouteParams,
) -> (PassThroughEndpoint, String) {
    scripted.state().adapter = Some(Arc::new(StubAdapter));
    let endpoint = endpoint(scripted, service, params, None);
    let adapter_id = match &endpoint.kind {
        EndpointKind::Adapter { adapter_id, .. } => adapter_id.clone(),
        EndpointKind::Url(_branch) => panic!("the target should resolve to an adapter"),
    };
    (endpoint, adapter_id)
}

pub(crate) fn url_endpoint(
    scripted: &Arc<Scripted>,
    params: PassThroughRouteParams,
) -> PassThroughEndpoint {
    let service = service(scripted);
    endpoint(scripted, service, params, None)
}

pub(crate) fn first_adapter_data(scripted: &Arc<Scripted>) -> JsonMap {
    scripted.state().adapter_called[0].1.clone()
}

pub(crate) fn first_relay_args(scripted: &Arc<Scripted>) -> PassThroughArgs {
    scripted.state().relayed[0].0.clone()
}

pub(crate) fn first_incoming(scripted: &Arc<Scripted>) -> IncomingRequest {
    scripted.state().relayed[0].1.clone()
}

pub(crate) fn first_header_call(scripted: &Arc<Scripted>) -> HeaderCallRecord {
    scripted.state().header_calls[0].clone()
}

pub(crate) fn query_params(pairs: &[(&str, &str)]) -> QueryParameters {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), QueryValue::Single((*value).to_owned())))
        .collect()
}

pub(crate) fn plain_query(pairs: &[(&str, &str)]) -> IndexMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

pub(crate) fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.insert(header_name(name), header_value(value));
    }
    map
}

pub(crate) fn proxy_error(code: &str, error_type: &str, message: &str) -> ProxyException {
    ProxyException {
        message: message.to_owned(),
        error_type: error_type.to_owned(),
        param: None,
        code: code.to_owned(),
        openai_code: Some(code.to_owned()),
        headers: BTreeMap::new(),
        provider_specific_fields: BTreeMap::new(),
    }
}

pub(crate) fn bytes_reply(status: u16, headers: &[(&str, &str)], body: &str) -> PassThroughReply {
    let mut map = IndexMap::new();
    for (name, value) in headers {
        map.insert((*name).to_owned(), (*value).to_owned());
    }
    PassThroughReply {
        status,
        headers: map,
        body: ReplyBody::Bytes(Bytes::from(body.to_owned())),
    }
}

pub(crate) fn stream_reply(chunks: &[&'static str]) -> PassThroughReply {
    let events: Vec<Result<Bytes, RelayError>> = chunks
        .iter()
        .map(|chunk| Ok(Bytes::from_static(chunk.as_bytes())))
        .collect();
    PassThroughReply {
        status: 200,
        headers: IndexMap::new(),
        body: ReplyBody::Stream(iter(events).boxed()),
    }
}

pub(crate) fn request(body: &str) -> Request {
    request_with(
        "POST",
        "/v1/chat/completions",
        &[("x-litellm-call-id", "call-1")],
        body,
    )
}

fn builder(method: &str, uri: &str) -> Builder {
    Request::builder().method(method).uri(uri)
}

pub(crate) fn request_with(
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Request {
    let mut request = builder(method, uri)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    for (name, value) in headers {
        request
            .headers_mut()
            .insert(header_name(name), header_value(value));
    }
    request
}

pub(crate) fn request_of(method: &str, uri: &str, content_type: &str, body: &str) -> Request {
    builder(method, uri)
        .header(CONTENT_TYPE, content_type)
        .body(Body::from(body.to_owned()))
        .unwrap()
}

pub(crate) fn header_name(name: &str) -> HeaderName {
    HeaderName::from_bytes(name.as_bytes()).unwrap()
}

pub(crate) fn header_value(value: &str) -> HeaderValue {
    HeaderValue::from_str(value).unwrap()
}

pub(crate) async fn call(
    endpoint: &PassThroughEndpoint,
    request: &mut Request,
    auth: &UserAPIKeyAuth,
    subpath: Option<&str>,
) -> Result<Response, Box<ProxyException>> {
    endpoint
        .call(EndpointCall {
            request,
            response: Response::new(Body::empty()),
            auth,
            subpath,
        })
        .await
}

pub(crate) async fn call_default(
    endpoint: &PassThroughEndpoint,
    request: &mut Request,
) -> Result<Response, Box<ProxyException>> {
    call(endpoint, request, &default_auth(), None).await
}

pub(crate) async fn json_body(response: Response) -> JsonValue {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

pub(crate) async fn body_text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

pub(crate) fn json(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

pub(crate) fn json_map(text: &str) -> JsonMap {
    match json(text) {
        JsonValue::Object(fields) => fields,
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::String(_)
        | JsonValue::Array(_) => panic!("the fixture is not a JSON object"),
    }
}

pub(crate) fn header_text(response: &Response, name: &str) -> String {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

pub(crate) fn default_auth() -> UserAPIKeyAuth {
    key(r#"{"api_key": "sk-test", "user_id": "user-1"}"#)
}
