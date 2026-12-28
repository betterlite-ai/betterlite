use std::sync::Arc;

use super::answer::{AnswerRequest, CalledRequest, answer};
use super::handler::{CreateCaller, CreateState, execute};
use crate::api::anthropic_messages_routes::errors::answer::sse_wrap_failure;
use crate::api::response_tail::{header_cost, header_input, logging_view};
use crate::api::responses_read_routes::error::internal;
use crate::cost_service::{CostService, deployment::calculate};
use crate::custom_headers::input::{CustomHeadersError, CustomHeadersInput, KeyHeaderView};
use crate::first_byte_sse::{ProducedResponse, open_sse_before_first_byte};
use crate::keepalive_interval::{DeploymentLookup, PingSetting, ttft_interval_for};
use crate::management_effects::wrapper::default_management_auth;
use crate::state::ServerState;
use crate::{pre_call::step_port::PreCallOutput, sse_error_frames::SseFailure};
use axum::{http::HeaderValue, response::Response};
use betterlite_auth::resolved_key::auth::{AuthError, UserAPIKeyAuth};
use betterlite_bedrock::model_name_normalizers::name_normalizers;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::responses_input_content::is_truthy;
use betterlite_core::cost::completion::lookup::{CatalogLookup, LookupSettings};
use betterlite_core::cost::prepare::{ResponseView, TypedResponse};
use betterlite_core::cost::recording::{CostRequest, PortFailure};
use betterlite_core::cost::usage::provider_cost::hidden_response_cost;
use betterlite_core::cost::usage::{BillingUsage, ResponseKind};
use betterlite_core::routes::CallType;
use betterlite_core::{cost::special::request::LoggingView, operation::responses::ResponsesResult};
use betterlite_models::model_registration::{JsonObject, merge::update_dictionary};
use betterlite_models::tool_signals::kwargs::{get_file_search_tool_call, get_web_search_options};
use betterlite_models::{decisions::Json, model_metadata_resolution::names::ModelCostMap};
use betterlite_models::{price_lookup::PriceLookup as _, tiered_pricing::Scalar};
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_openai::edenai_common::set_response_cost;
use betterlite_openai::{chat::deployment::ChatDeployment, openai_base_config::Object};
use betterlite_provider::pricing::grounding::ProviderFormulas;
use indexmap::IndexMap;
use serde_json::value::to_raw_value;

const CUSTOM_LLM_PROVIDER: &str = "custom_llm_provider";

pub(super) async fn respond(
    state: Arc<CreateState>,
    prepared: PreCallOutput,
    caller: CreateCaller,
) -> Response {
    let interval = keepalive(&state, &prepared);
    let call_id = prepared.logging.litellm_call_id.clone();
    let produced = async move {
        Ok::<ProducedResponse, SseFailure>(Box::pin(execute(&state, prepared, caller)).await)
    };
    let mut response =
        open_sse_before_first_byte(Box::pin(produced), interval, "text/event-stream", None)
            .await
            .unwrap_or_else(|error| sse_wrap_failure(&error));
    if let Ok(value) = HeaderValue::from_str(&call_id) {
        response.headers_mut().insert("x-litellm-call-id", value);
    }
    response
}

fn keepalive(state: &CreateState, prepared: &PreCallOutput) -> Option<PingSetting> {
    let view = state.server.shared.router_views.current();
    let settings = &state.server.config.sections.assistant_keepalive;
    let lookup = view
        .as_ref()
        .map(|router| -> &dyn DeploymentLookup { router });
    ttft_interval_for(
        lookup,
        &JsonValue::Object(prepared.data.clone()),
        // ast-grep-ignore: no-long-names - the shared config field retains its wire name
        settings.sse_keepalive_ping_interval_seconds.as_ref(),
    )
    .map(|duration| PingSetting::Seconds(duration.as_secs_f64()))
}

#[derive(Debug, thiserror::Error)]
pub(super) enum HeaderError {
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error(transparent)]
    Key(#[from] CustomHeadersError),
    #[error(transparent)]
    Logging(#[from] ResponseRewriteError),
}

pub(super) fn headers(
    version: &str,
    prepared: &PreCallOutput,
    source_key: Option<&UserAPIKeyAuth>,
) -> Result<CustomHeadersInput, HeaderError> {
    let auth = default_management_auth(source_key)?;
    let (logging, request_data) = logging_view(prepared)?;
    let key = KeyHeaderView::from_key(&auth)?;
    let call_id = &prepared.logging.litellm_call_id;
    let empty = Object::new();
    let mut input = header_input(key, Some(call_id), &empty, &empty, None);
    input.request_data = request_data;
    input.version = Some(version.to_owned());
    input.logging = Some(logging);
    Ok(input)
}

// Price the native response before the route replaces its model with the client's alias.
pub(crate) async fn priced(
    server: &ServerState,
    mut created: ResponsesResult,
    index: Option<usize>,
    data: &Object,
) -> ResponsesResult {
    let ResponsesResult::Responses(stamped) = &mut created else {
        return created;
    };
    let hidden = &mut stamped.hidden;
    // Native creation stamps a fresh provider map. Eden AI's reported cost survives on usage.
    if text(hidden.get(CUSTOM_LLM_PROVIDER)) == Some("edenai") {
        let reported = stamped.response.usage.as_ref().and_then(|usage| usage.cost);
        set_response_cost(hidden, reported);
    }
    if !matches!(hidden.get("response_cost"), None | Some(Json::Null)) {
        return created;
    }
    if let Ok(Some(cost)) = hidden_response_cost(Some(hidden)) {
        hidden.insert("response_cost".to_owned(), decimal_json(cost));
        return created;
    }
    if let Some(slot) = index
        && let Some(deployment) = server.executor.deployments.get(slot)
        && let Ok(inputs) = CostInputs::read(data, &stamped.response, hidden)
    {
        let empty = JsonObject::new();
        let request = cost_request(deployment, hidden, &inputs, &empty, CallType::Aresponses);
        if let Some(cost) = calculate(server, slot, request).await {
            hidden.insert("response_cost".to_owned(), decimal_json(cost));
        }
    }
    created
}

// A provider-prefixed alias can resolve to a different registration key.
pub(crate) fn registration_key(lookup: &CatalogLookup, map: &ModelCostMap, id: &str) -> String {
    if !map.entries.contains_key(id)
        && let Some(mut info) = lookup.effective_model_info(id, None)
        && let Some(Scalar::Text(key)) = info.remove("key")
        && map.entries.contains_key(&key)
    {
        return key;
    }
    id.to_owned()
}

pub(crate) fn deployment_lookup(
    server: &ServerState,
    shared: &CostService<ProviderFormulas>,
    id: &str,
    rates: &JsonObject,
) -> Result<CatalogLookup, PortFailure> {
    let snapshot = server.shared.model_cost.load();
    let catalog = &snapshot.cost_map.entries;
    let key = registration_key(&shared.lookup, &snapshot.cost_map, id);
    let source = catalog.get(&key).map_or("{}", |row| row.get());
    let mut entry = serde_json::from_str(source)?;
    update_dictionary(&mut entry, rates);
    let raw = to_raw_value(&entry)?;
    let mut entries = IndexMap::from([(key.as_str(), raw.as_ref())]);
    for (name, price) in catalog {
        entries.entry(name.as_str()).or_insert(price.as_ref());
    }
    let bytes = serde_json::to_vec(&entries)?;
    let defaults = shared.lookup.resolution();
    let settings = LookupSettings {
        known_model_names: defaults.known_model_names.clone(),
        custom_providers: defaults.custom_providers.clone(),
        environment: defaults.environment.clone(),
        policies: defaults.policies,
        globals: defaults.globals,
        normalizers: name_normalizers(),
    };
    let models = Arc::clone(&snapshot.catalog);
    Ok(CatalogLookup::new(&bytes, models, settings)?)
}

// Pricing reads requested options and the tool calls that actually completed from different objects.
pub(crate) struct CostInputs<'reply> {
    params: JsonObject,
    tools: JsonObject,
    body: Json,
    view: ResponseView<'reply>,
}

impl<'reply> CostInputs<'reply> {
    fn read(
        data: &Object,
        response: &'reply ResponsesApiResponse,
        hidden: &'reply JsonObject,
    ) -> Result<Self, ResponseRewriteError> {
        let params = transcode(data)?;
        let usage = response.usage.as_ref();
        let view = ResponseView::Typed(TypedResponse {
            kind: ResponseKind::Responses,
            model: response.model.as_deref(),
            usage: usage.map_or(BillingUsage::Absent, BillingUsage::Response),
            service_tier: text(response.extra.get("service_tier")),
            hidden_params: Some(hidden),
        });
        Ok(Self::new(params, transcode(response)?, view))
    }

    pub(crate) fn new(params: JsonObject, body: Json, view: ResponseView<'reply>) -> Self {
        let mut tools = JsonObject::new();
        if let Ok(Some(web)) = get_web_search_options(&params) {
            tools.insert("web_search_options".to_owned(), Json::Object(web.fields));
        }
        if let Ok(Some(file)) = get_file_search_tool_call(&params) {
            tools.insert("file_search".to_owned(), Json::Object(file.fields));
        }
        Self {
            params,
            tools,
            body,
            view,
        }
    }
}

pub(crate) const fn text(value: Option<&Json>) -> Option<&str> {
    match value {
        Some(Json::Text(name)) => Some(name.as_str()),
        _ => None,
    }
}

pub(crate) fn cost_request<'call>(
    deployment: &'call ChatDeployment,
    hidden: &'call JsonObject,
    inputs: &'call CostInputs<'_>,
    empty: &'call JsonObject,
    call_type: CallType,
) -> CostRequest<'call> {
    let model = deployment.litellm_model.as_str();
    // A replay resets optional parameters but keeps the original tool settings.
    let replay = matches!(hidden.get("cache_hit"), Some(Json::Bool(true)));
    CostRequest {
        model,
        // LiteLLM prices the replay for the header before recording the cache hit for spend.
        cache_hit: Some(false),
        custom_llm_provider: text(hidden.get(CUSTOM_LLM_PROVIDER)),
        base_model: None,
        call_type: <&str>::from(call_type),
        optional_params: if replay { empty } else { &inputs.params },
        custom_pricing: false,
        prompt: "",
        standard_built_in_tools_params: &inputs.tools,
        router_model_id: Some(&deployment.model_id),
        data_residency: None,
        vertex_location: None,
        region_name: None,
        body: Some(&inputs.body),
        logging: LoggingView {
            model: Some(model),
            params: Some(&inputs.params),
            timing: None,
        },
        response: &inputs.view,
    }
}

pub(super) async fn answered(
    state: &CreateState,
    created: ResponsesResult,
    headers: &mut CustomHeadersInput,
    request: &AnswerRequest<'_>,
    called: &mut CalledRequest,
) -> ProducedResponse {
    if let ResponsesResult::Responses(stamped) = &created {
        let hidden: Object = match transcode(&stamped.hidden) {
            Ok(fields) => fields,
            Err(error) => return ProducedResponse::Plain(internal(&error.to_string())),
        };
        if let Some(JsonValue::Object(extra)) = hidden.get("additional_headers") {
            headers.extra.extend(extra.clone());
        }
        headers.response_cost =
            header_cost(&hidden, &called.hooked.data).filter(|cost| is_truthy(Some(cost)));
        headers.hidden_params = hidden;
    }
    answer(state, created, request, &headers.hidden_params, called).await
}
