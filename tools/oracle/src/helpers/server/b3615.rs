use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::{Body, Bytes, to_bytes};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::assistant_keepalive::PingSetting;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::passthrough_policies::query_merge::{QueryParameters, QueryValue};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::guardrails::callback_caps::errors::ProxyException;
use betterlite_server::pass_through_lifecycle::handler::{PassThroughReply, ReplyBody};
use betterlite_server::passthrough_route_factory::ports::{
    AdapterAnswer, AdapterRoute, Adapters, CompletionAdapter, CompletionRuntime, CompletionService,
    PassThroughRelay, RouterFacts, SseOpener,
};
use betterlite_server::passthrough_route_factory::state::{
    PassThroughState, set_passthrough_state, take_passthrough_state,
};
use betterlite_server::passthrough_route_factory::testing::{Scripted, ScriptedState, StubAdapter};
use betterlite_server::passthrough_route_factory::{
    EndpointCall, EndpointDeps, EndpointKind, FactoryParts, PassThroughEndpoint,
    PassThroughRouteParams, create_endpoint,
};
use betterlite_server::pre_call::rewrites::CliOverrides;
use betterlite_server::proxy_config_state::state::ProxyConfigState;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::runtime::Builder;

const CALL_ID: &str = "b3615-call";
const PATH: &str = "/custom";
const BODY: &str = "upstream";

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Input {
    operation: String,
    body: Value,
    general_settings: JsonMap,
    user_model: Option<String>,
    temperature: Option<f64>,
    request_timeout: Option<f64>,
    model_alias_map: BTreeMap<String, String>,
    aliases: BTreeMap<String, String>,
    model_names: Vec<String>,
    default_deployment: bool,
    deployment_names: Vec<String>,
    recognized: Vec<String>,
    answer: Value,
    target: String,
    adapter_resolves: bool,
    custom_headers: BTreeMap<String, String>,
    include_subpath: bool,
    is_streaming_request: bool,
    default_query_params: Option<BTreeMap<String, String>>,
    ping_seconds: Option<f64>,
    request_body: String,
    subpath: Option<String>,
    state_custom_body: Option<Value>,
    state_raw_body: Option<String>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread().build().or_value_error()?;
        if input.operation == "create_route" {
            runtime.block_on(route(input))
        } else {
            runtime.block_on(chat(input))
        }
    }
}

async fn chat(input: &Input) -> HelperResult {
    let scripted = Arc::new(Scripted::default());
    {
        let mut state = scripted.state();
        state.router = Some(router_facts(input));
        state.recognized = input.recognized.clone();
        state.adapter = Some(Arc::new(StubAdapter));
        state.answer = AdapterAnswer {
            body: input.answer.clone(),
            hidden_params: None,
        };
    }
    let endpoint = build_endpoint(
        &scripted,
        build_service(input, &scripted)?,
        route_params(input),
        None,
    );
    let key = build_key(input)?;
    let mut request = build_request(input)?;
    let result = endpoint
        .call(EndpointCall {
            request: &mut request,
            response: Response::new(Body::empty()),
            auth: &key,
            subpath: None,
        })
        .await;
    let (response, error) = match result {
        Ok(response) => (Some(body_json(response).await?), None),
        Err(error) => (None, Some(error_json(&error))),
    };
    Ok(chat_answer(&scripted.state(), response, error))
}

fn chat_answer(state: &ScriptedState, response: Option<Value>, error: Option<Value>) -> Value {
    let (route, mut data) = match state.adapter_called.first() {
        Some((route, data)) => (Some(route_name(*route)), Some(data.clone())),
        None => (None, state.failed.first().map(|(_, data)| data.clone())),
    };
    if let Some(fields) = data.as_mut() {
        fields.insert("adapter_id".to_owned(), json!("adapter-id"));
    }
    let status = state
        .statuses
        .first()
        .map(|(call_id, status)| json!([call_id, status]));
    json!({
        "route": route,
        "data": data,
        "response": response,
        "status": status,
        "error": error,
    })
}

async fn route(input: &Input) -> HelperResult {
    let scripted = Arc::new(Scripted::default());
    prepare_route(&scripted, input);
    let ping = input.ping_seconds.map(PingSetting::Seconds);
    let endpoint = build_endpoint(
        &scripted,
        build_service(input, &scripted)?,
        route_params(input),
        ping,
    );
    if let EndpointKind::Adapter { .. } = &endpoint.kind {
        return Ok(adapter_answer(&scripted));
    }
    let key = build_key(input)?;
    let mut request = build_request(input)?;
    let response = call_url(&endpoint, &mut request, &key, input.subpath.as_deref()).await?;
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .or_value_error()?;
    let cleared = take_passthrough_state(request.extensions_mut()).is_none();
    let body = String::from_utf8_lossy(&bytes).into_owned();
    Ok(url_answer(&scripted.state(), status, body, cleared))
}

fn prepare_route(scripted: &Arc<Scripted>, input: &Input) {
    let mut state = scripted.state();
    state.adapter = input
        .adapter_resolves
        .then(|| Arc::new(StubAdapter) as Arc<dyn CompletionAdapter>);
    state.reply = Some(PassThroughReply {
        status: 200,
        headers: Default::default(),
        body: ReplyBody::Bytes(Bytes::from_static(BODY.as_bytes())),
    });
}

async fn call_url(
    endpoint: &PassThroughEndpoint,
    request: &mut Request,
    key: &UserAPIKeyAuth,
    subpath: Option<&str>,
) -> Result<Response, Box<HelperError>> {
    endpoint
        .call(EndpointCall {
            request,
            response: Response::new(Body::empty()),
            auth: key,
            subpath,
        })
        .await
        .map_err(|error| failure("ProxyException", &error.message))
}

fn adapter_answer(scripted: &Arc<Scripted>) -> Value {
    json!({
        "kind": "adapter",
        "installed": !scripted.state().installed.is_empty(),
        "relay": null,
        "ping": null,
        "state_after": null,
        "reply": null,
    })
}

fn url_answer(state: &ScriptedState, status: u16, body: String, cleared: bool) -> Value {
    let relay = state.relayed.first().map(|(args, incoming)| {
        json!({
            "target": args.target,
            "custom_headers": headers_json(&args.custom_headers),
            "query_params": args.query_params,
            "default_query_params": args.default_query_params,
            "stream": args.stream,
            "custom_body": args.custom_body,
            "body": String::from_utf8_lossy(&incoming.body.bytes).into_owned(),
        })
    });
    let ping = state
        .pings
        .first()
        .cloned()
        .flatten()
        .and_then(|setting| match setting {
            PingSetting::Seconds(seconds) => Some(seconds),
            PingSetting::Text(_text) => None,
        });
    json!({
        "kind": "url",
        "installed": false,
        "relay": relay,
        "ping": ping,
        "state_after": cleared,
        "reply": {"status": status, "body": body},
    })
}

fn router_facts(input: &Input) -> RouterFacts {
    RouterFacts {
        model_names: input.model_names.clone(),
        has_default_deployment: input.default_deployment,
        pattern_count: 0,
        deployment_names: input.deployment_names.clone(),
    }
}

fn build_service(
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

fn route_params(input: &Input) -> PassThroughRouteParams {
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

fn build_endpoint(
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

fn build_key(input: &Input) -> Result<UserAPIKeyAuth, Box<HelperError>> {
    let aliases: JsonData = serde_json::from_value(json!(input.aliases)).or_value_error()?;
    let fields = BTreeMap::from([
        (
            "api_key".to_owned(),
            JsonData::String("sk-oracle".to_owned()),
        ),
        (
            "user_id".to_owned(),
            JsonData::String("user-oracle".to_owned()),
        ),
        ("aliases".to_owned(), aliases),
    ]);
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).or_value_error()
}

fn build_request(input: &Input) -> Result<Request, Box<HelperError>> {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(PATH)
        .header(CONTENT_TYPE, "application/json")
        .header("x-litellm-call-id", CALL_ID)
        .body(Body::from(input.request_body.clone()))
        .or_value_error()?;
    if input.state_custom_body.is_some() || input.state_raw_body.is_some() {
        let custom_body = input
            .state_custom_body
            .as_ref()
            .map(|body| serde_json::from_value(body.clone()))
            .transpose()
            .or_value_error()?;
        set_passthrough_state(
            request.extensions_mut(),
            PassThroughState {
                custom_body,
                raw_body: input
                    .state_raw_body
                    .as_ref()
                    .map(|raw| Bytes::from(raw.clone())),
                deployment_model_info: None,
            },
        );
    }
    Ok(request)
}

async fn body_json(response: Response) -> Result<Value, Box<HelperError>> {
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .or_value_error()?;
    serde_json::from_slice(&bytes).or_value_error()
}

fn route_name(route: AdapterRoute) -> &'static str {
    match route {
        AdapterRoute::Direct => "direct",
        AdapterRoute::Router => "router",
        AdapterRoute::RouterDeployment => "router_deployment",
    }
}

fn error_json(error: &ProxyException) -> Value {
    json!({
        "message": error.message,
        "type": error.error_type,
        "param": error.param,
        "code": error.code,
        "headers": error.headers,
    })
}

fn headers_json(headers: &HeaderMap) -> Value {
    let mut fields = JsonMap::new();
    for (name, value) in headers {
        if let Ok(text) = value.to_str() {
            fields.insert(name.as_str().to_owned(), json!(text));
        }
    }
    Value::Object(fields)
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

fn failure(class: &str, message: &str) -> Box<HelperError> {
    Box::new(HelperError {
        class: class.to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message: message.to_owned(),
    })
}
