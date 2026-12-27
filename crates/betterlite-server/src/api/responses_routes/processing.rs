use std::sync::Arc;

use super::answer::{AnswerRequest, CalledRequest, answer};
use super::handler::{CreateCaller, CreateState, execute};
use crate::api::anthropic_messages_routes::errors::answer::sse_wrap_failure;
use crate::api::response_tail::{header_cost, logging_view};
use crate::api::responses_read_routes::error::internal;
use crate::cost_service::{CostService, NeverCounts, Policies, calculation::ServiceCost};
use crate::custom_headers::input::{CustomHeadersError, CustomHeadersInput, KeyHeaderView};
use crate::first_byte_sse::{ProducedResponse, open_sse_before_first_byte};
use crate::keepalive_interval::{DeploymentLookup, PingSetting, ttft_interval_for};
use crate::management_effects::wrapper::default_management_auth;
use crate::pre_call::step_port::PreCallOutput;
use crate::sse_error_frames::SseFailure;
use axum::http::HeaderValue;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::{AuthError, UserAPIKeyAuth};
use betterlite_bedrock::model_name_normalizers::name_normalizers;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::cost::completion::lookup::{CatalogLookup, LookupSettings};
use betterlite_core::cost::prepare::{ResponseView, TypedResponse};
use betterlite_core::cost::recording::{CostCalculation as _, CostRequest, PortFailure};
use betterlite_core::cost::special::request::LoggingView;
use betterlite_core::cost::usage::provider_cost::hidden_response_cost;
use betterlite_core::cost::usage::{BillingUsage, ResponseKind};
use betterlite_core::operation::responses::ResponsesResult;
use betterlite_models::tool_signals::kwargs::{get_file_search_tool_call, get_web_search_options};
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_openai::api::responses_objects::{ResponseApiUsage, ResponsesApiResponse};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::edenai_common::set_response_cost;
use betterlite_openai::openai_base_config::Object;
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
        match open_sse_before_first_byte(Box::pin(produced), interval, "text/event-stream", None)
            .await
        {
            Ok(response) => response,
            Err(error) => sse_wrap_failure(&error),
        };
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
    let model_region = key.allowed_model_region.clone();
    Ok(CustomHeadersInput {
        key,
        call_id: Some(prepared.logging.litellm_call_id.clone()),
        version: Some(version.to_owned()),
        model_region,
        request_data,
        logging: Some(logging),
        read_timing_from_logging: true,
        model_id: None,
        cache_key: None,
        api_base: None,
        response_cost: None,
        hidden_params: Object::default(),
        fastest_batch: None,
        timeout: None,
        extra: Vec::new(),
    })
}

// Price the native response before the route replaces its model with the client's alias.
pub(super) async fn priced(
    state: &CreateState,
    mut created: ResponsesResult,
    deployment: &ChatDeployment,
    rates: Option<JsonObject>,
    data: &Object,
) -> ResponsesResult {
    let ResponsesResult::Responses(stamped) = &mut created else {
        return created;
    };
    let hidden = &mut stamped.hidden;
    let usage = stamped.response.usage.as_ref();
    let id = deployment.model_id.as_str();
    // Native creation stamps a fresh provider map. Eden AI's reported cost survives on usage.
    if matches!(hidden.get(CUSTOM_LLM_PROVIDER), Some(Json::Text(name)) if name == "edenai") {
        set_response_cost(hidden, usage.and_then(|value| value.cost));
    }
    if matches!(hidden.get("response_cost"), None | Some(Json::Null)) {
        if let Ok(Some(cost)) = hidden_response_cost(Some(hidden)) {
            hidden.insert("response_cost".to_owned(), decimal_json(cost));
        } else if let (Some(tokens), Ok(service)) = (usage, &state.server.cost_service.service)
            && let Ok(inputs) = CostInputs::read(data, &stamped.response, tokens, hidden)
            && let Ok(scoped) = rates
                .map(|entry| deployment_service(state, service, id, entry))
                .transpose()
                .inspect_err(|error| tracing::warn!(%error, "cannot build deployment cost lookup"))
        {
            let empty = JsonObject::new();
            let request = cost_request(deployment, scoped.is_some(), hidden, &inputs, &empty);
            let calculator = ServiceCost {
                service: scoped.as_ref().unwrap_or(service),
                counter: &NeverCounts,
            };
            if let Ok(charge) = calculator.calculate(&request).await {
                hidden.insert("response_cost".to_owned(), decimal_json(charge.amount));
            }
        }
    }
    created
}

// Custom prices belong to the selected deployment ID, never the shared backend model.
fn deployment_service(
    state: &CreateState,
    shared: &CostService<ProviderFormulas>,
    id: &str,
    mut entry: JsonObject,
) -> Result<CostService<ProviderFormulas>, PortFailure> {
    // Decimal serializes scalar rates as strings, while the catalog consumes JSON numbers.
    for value in entry.values_mut() {
        if let Json::Text(text) = value {
            *value = Json::Number(text.parse()?);
        }
    }
    let raw = to_raw_value(&entry)?;
    let snapshot = state.server.shared.model_cost.load();
    let mut entries = IndexMap::from([(id, raw.as_ref())]);
    for (name, price) in &snapshot.cost_map.entries {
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
    Ok(CostService::new(
        CatalogLookup::new(&bytes, Arc::clone(&snapshot.catalog), settings)?,
        &state.server.config.sections.cost_adjustments,
        Policies::native(),
        shared.database.clone(),
        Arc::clone(&shared.overrides),
    )?)
}

// Pricing reads requested options and the tool calls that actually completed from different objects.
struct CostInputs<'reply> {
    params: JsonObject,
    tools: JsonObject,
    body: Json,
    view: ResponseView<'reply>,
}

impl<'reply> CostInputs<'reply> {
    fn read(
        data: &Object,
        response: &'reply ResponsesApiResponse,
        tokens: &'reply ResponseApiUsage,
        hidden: &'reply JsonObject,
    ) -> Result<Self, ResponseRewriteError> {
        let params = transcode(data)?;
        let mut tools = JsonObject::new();
        if let Ok(Some(web)) = get_web_search_options(&params) {
            tools.insert("web_search_options".to_owned(), Json::Object(web.fields));
        }
        if let Ok(Some(file)) = get_file_search_tool_call(&params) {
            tools.insert("file_search".to_owned(), Json::Object(file.fields));
        }
        let service_tier = if let Some(Json::Text(tier)) = response.extra.get("service_tier") {
            Some(tier.as_str())
        } else {
            None
        };
        Ok(Self {
            params,
            tools,
            body: transcode(response)?,
            view: ResponseView::Typed(TypedResponse {
                kind: ResponseKind::Responses,
                model: response.model.as_deref(),
                usage: BillingUsage::Response(tokens),
                service_tier,
                hidden_params: Some(hidden),
            }),
        })
    }
}

fn cost_request<'call>(
    deployment: &'call ChatDeployment,
    custom_pricing: bool,
    hidden: &'call JsonObject,
    inputs: &'call CostInputs<'_>,
    empty: &'call JsonObject,
) -> CostRequest<'call> {
    let model = deployment.litellm_model.as_str();
    let provider = if let Some(Json::Text(name)) = hidden.get(CUSTOM_LLM_PROVIDER) {
        Some(name.as_str())
    } else {
        None
    };
    // A replay resets optional parameters but keeps the original tool settings.
    let replay = matches!(hidden.get("cache_hit"), Some(Json::Bool(true)));
    CostRequest {
        model,
        // LiteLLM prices the replay for the header before recording the cache hit for spend.
        cache_hit: Some(false),
        custom_llm_provider: provider,
        base_model: None,
        call_type: "aresponses",
        optional_params: if replay { empty } else { &inputs.params },
        custom_pricing,
        prompt: "",
        standard_built_in_tools_params: &inputs.tools,
        router_model_id: custom_pricing.then_some(deployment.model_id.as_str()),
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
        headers.response_cost = header_cost(&hidden, &called.hooked.data);
        headers.hidden_params = hidden;
    }
    answer(state, created, request, &headers.hidden_params, called).await
}
