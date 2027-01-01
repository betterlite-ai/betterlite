use std::sync::Arc;

use axum::http::HeaderMap;
use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::cost::recording::answer_parts::answer_view;
use betterlite_core::cost::usage::ResponseKind;
use betterlite_core::routes::CallType;
use betterlite_logging::logging_pre_post::masking::mask_api_base;
use betterlite_logging::outage_alerts::ports::{OutageApiBase as _, OutageDeployments as _};
use betterlite_models::call_helpers::headers::{AdditionalHeaders, set_provider_response_headers};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::files::stream::flatten_headers;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_provider::provider::Provider;

use crate::app::callbacks::alerting::outage::router::RouterOutagePorts;
use crate::cost_service::deployment::{CUSTOM_LLM_PROVIDER, CostInputs, calculate, cost_request};
use crate::state::ServerState;

// the chat answer's hidden params the text answer copies: completion() names the provider and the aws region, and the handler keeps the raw and projected headers
pub(super) fn bridged_hidden(
    upstream: &HeaderMap,
    deployment: &ChatDeployment,
    server: &ServerState,
) -> JsonObject {
    let mut hidden = JsonObject::new();
    let provider = Json::Text(Provider::slug(deployment).to_owned());
    hidden.insert(CUSTOM_LLM_PROVIDER.to_owned(), provider);
    let rows = &server.executor.deployments;
    // a reservation shares its public row's generated id, so the group tells them apart
    let slot = rows.iter().position(|row| {
        row.model_id == deployment.model_id && row.model_group == deployment.model_group
    });
    let aws = &server.config.sections.bedrock_settings.deployments;
    let region = slot.and_then(|index| aws.get(index)?.region_name.clone());
    hidden.insert(
        "region_name".to_owned(),
        region.map_or(Json::Null, Json::Text),
    );
    if upstream.is_empty() {
        return hidden;
    }
    let raw = flatten_headers(upstream);
    let projected = set_provider_response_headers(&AdditionalHeaders::default(), &raw);
    let pairs = projected.headers.into_iter();
    let headers = pairs
        .map(|(name, value)| (name, Json::Text(value)))
        .collect();
    hidden.insert("headers".to_owned(), Json::Object(headers));
    let additional = Json::Object(projected.additional_headers);
    hidden.insert("additional_headers".to_owned(), additional);
    hidden
}

// set_hidden_params: the router's deployment id, and get_api_base over the deployment's own params, masked before any callback reads it
pub(super) fn deployment_hidden(
    hidden: &mut JsonObject,
    deployment: &ChatDeployment,
    server: &ServerState,
) {
    let named = Json::Text(deployment.model_id.clone());
    hidden.insert("model_id".to_owned(), named);
    let ports = RouterOutagePorts {
        view: server.shared.router_views.current(),
        catalog: Arc::clone(&server.shared.model_cost.load().catalog),
    };
    let id = deployment.model_id.as_str();
    let found = ports.deployment(id).and_then(|listed| match listed {
        Some(row) => ports.api_base(&row.model, id),
        // a server without a router keeps the base the transport resolved; a regional one has none
        None => Ok((!deployment.api_base.is_empty()).then(|| deployment.api_base.clone())),
    });
    let base = found
        .inspect_err(|error| tracing::debug!(%error, "the logged api base could not be resolved"))
        .ok()
        .flatten();
    let logged = base.map_or(Json::Null, |written| Json::Text(mask_api_base(&written)));
    hidden.insert("api_base".to_owned(), logged);
}

// _response_cost_calculator prices with the deployment's own rates, which the router hands the call among its litellm_params
pub(super) async fn deployment_cost(
    server: &ServerState,
    logged: &mut Json,
    deployment: &ChatDeployment,
    data: &JsonMap,
) {
    let rows = &server.executor.deployments;
    let Some(slot) = rows.iter().position(|row| {
        row.model_id == deployment.model_id && row.model_group == deployment.model_group
    }) else {
        return;
    };
    let Ok(params) = transcode::<_, JsonObject>(data) else {
        return;
    };
    let cost = {
        let body: &Json = logged;
        let Json::Object(fields) = body else {
            return;
        };
        let (Some(Json::Object(hidden)), Ok(view)) = (
            fields.get("_hidden_params"),
            answer_view(ResponseKind::TextCompletion, body),
        ) else {
            return;
        };
        let inputs = CostInputs::new(params, body.clone(), view);
        let empty = JsonObject::new();
        let bill = cost_request(
            deployment,
            hidden,
            &inputs,
            &empty,
            CallType::AtextCompletion,
        );
        Box::pin(calculate(server, slot, bill)).await
    };
    if let Some(priced) = cost
        && let Json::Object(fields) = logged
        && let Some(Json::Object(hidden)) = fields.get_mut("_hidden_params")
    {
        hidden.insert("response_cost".to_owned(), decimal_json(priced.amount));
    }
}
