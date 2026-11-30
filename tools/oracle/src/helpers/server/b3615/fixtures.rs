use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::assistant_keepalive::PingSetting;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::passthrough_policies::query_merge::{QueryParameters, QueryValue};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_server::passthrough_route_factory::ports::{
    Adapters, CompletionRuntime, CompletionService, PassThroughRelay, RouterFacts, SseOpener,
};
use betterlite_server::passthrough_route_factory::state::{
    PassThroughState, set_passthrough_state,
};
use betterlite_server::passthrough_route_factory::testing::Scripted;
use betterlite_server::passthrough_route_factory::{
    EndpointDeps, FactoryParts, PassThroughEndpoint, PassThroughRouteParams, create_endpoint,
};
use betterlite_server::pre_call::rewrites::CliOverrides;
use betterlite_server::proxy_config_state::state::ProxyConfigState;
use serde_json::{Value, json};

use super::{CALL_ID, Input, PATH};

pub(super) fn router_facts(input: &Input) -> RouterFacts {
    RouterFacts {
        model_names: input.model_names.clone(),
        has_default_deployment: input.default_deployment,
        pattern_count: 0,
        deployment_names: input.deployment_names.clone(),
    }
}

pub(super) fn build_service(
    input: &Input,
    scripted: &Arc<Scripted>,
) -> Result<CompletionService, Box<HelperError>> {
    let runtime: Arc<dyn CompletionRuntime> = Arc::clone(scripted);
    Ok(CompletionService {
        runtime,
        general_settings: input.general_settings.clone(),
        proxy_config: Arc::new(ProxyConfigState::new(PathBuf::from("config.yaml"), false)),
        cli: CliOverrides {
            temperature: input.temperature,
            request_timeout: input.request_timeout,
            max_tokens: None,
            api_base: None,
        },
        user_model: input.user_model.clone(),
        version: None,
        model_alias_map: input.model_alias_map.clone(),
    })
}

pub(super) fn route_params(input: &Input) -> PassThroughRouteParams {
    PassThroughRouteParams {
        endpoint: PATH.to_owned(),
        target: input.target.clone(),
        custom_headers: header_map(&input.custom_headers),
        forward_headers: None,
        merge_query_params: None,
        include_subpath: Some(input.include_subpath),
        cost_per_request: None,
        custom_llm_provider: None,
        is_streaming_request: Some(input.is_streaming_request),
        query_params: None,
        default_query_params: input.default_query_params.as_ref().map(query_parameters),
        guardrails: None,
        config_file_path: None,
        timeout: None,
    }
}

pub(super) fn build_endpoint(
    scripted: &Arc<Scripted>,
    completion: CompletionService,
    params: PassThroughRouteParams,
    ping_interval_seconds: Option<PingSetting>,
) -> PassThroughEndpoint {
    let relay: Arc<dyn PassThroughRelay> = Arc::clone(scripted);
    let adapters: Arc<dyn Adapters> = Arc::clone(scripted);
    let sse: Arc<dyn SseOpener> = Arc::clone(scripted);
    create_endpoint(
        EndpointDeps {
            relay,
            parts: FactoryParts {
                completion: Arc::new(completion),
                adapters,
                sse,
                ping_interval_seconds,
            },
        },
        params,
    )
}

pub(super) fn build_key(input: &Input) -> Result<UserAPIKeyAuth, Box<HelperError>> {
    let aliases: JsonData = serde_json::from_value(json!(input.aliases)).or_value_error()?;
    let mut fields = BTreeMap::new();
    fields.insert(
        "api_key".to_owned(),
        JsonData::String("sk-oracle".to_owned()),
    );
    fields.insert(
        "user_id".to_owned(),
        JsonData::String("user-oracle".to_owned()),
    );
    fields.insert("aliases".to_owned(), aliases);
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).or_value_error()
}

pub(super) fn build_request(input: &Input) -> Result<Request, Box<HelperError>> {
    let mut request = request_envelope(input)?;
    attach_state(&mut request, input)?;
    Ok(request)
}

fn request_envelope(input: &Input) -> Result<Request, Box<HelperError>> {
    Request::builder()
        .method(Method::POST)
        .uri(PATH)
        .header(CONTENT_TYPE, "application/json")
        .header("x-litellm-call-id", CALL_ID)
        .body(Body::from(input.request_body.clone()))
        .or_value_error()
}

fn attach_state(request: &mut Request, input: &Input) -> Result<(), Box<HelperError>> {
    let Some(state) = state_of(input)? else {
        return Ok(());
    };
    set_passthrough_state(request.extensions_mut(), state);
    Ok(())
}

fn state_of(input: &Input) -> Result<Option<PassThroughState>, Box<HelperError>> {
    if input.state_custom_body.is_none() && input.state_raw_body.is_none() {
        return Ok(None);
    }
    let custom_body = input
        .state_custom_body
        .as_ref()
        .map(|body| serde_json::from_value(body.clone()))
        .transpose()
        .or_value_error()?;
    Ok(Some(PassThroughState {
        custom_body,
        raw_body: input
            .state_raw_body
            .as_ref()
            .map(|raw| Bytes::from(raw.clone())),
        deployment_model_info: None,
    }))
}

fn header_map(headers: &BTreeMap<String, String>) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) else {
            continue;
        };
        map.insert(name, value);
    }
    map
}

fn query_parameters(params: &BTreeMap<String, String>) -> QueryParameters {
    params
        .iter()
        .map(|(name, value)| (name.clone(), QueryValue::Single(value.clone())))
        .collect()
}

pub(super) fn failure(class: &str, message: &str) -> Box<HelperError> {
    Box::new(HelperError {
        class: class.to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message: message.to_owned(),
    })
}

pub(super) fn headers_json(headers: &HeaderMap) -> Value {
    let mut fields = JsonMap::new();
    for (name, value) in headers {
        if let Ok(text) = value.to_str() {
            fields.insert(name.as_str().to_owned(), json!(text));
        }
    }
    Value::Object(fields)
}
