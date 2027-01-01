use std::sync::{Arc, Mutex, PoisonError};

use axum::http::HeaderMap;
use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::cost::context::response_time::ResponseTiming;
use betterlite_core::cost::recording::answer_parts::answer_view;
use betterlite_core::cost::usage::ResponseKind;
use betterlite_core::routes::CallType;
use betterlite_logging::fields::timestamps::Moment;
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_logging::logging_pre_post::masking::mask_api_base;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::outage_alerts::ports::{OutageApiBase as _, OutageDeployments as _};
use betterlite_models::call_helpers::headers::{AdditionalHeaders, set_provider_response_headers};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::files::stream::flatten_headers;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::text_completion_execution::log::TracingCompletionLog;
use betterlite_openai::text_completion_transport::logging::{
    CompletionLogger, PostCallRecord, PreCallRecord, StreamDefaults,
};
use betterlite_provider::provider::Provider;
use betterlite_sdk::call_wrapper::ports::CallTimes;

use crate::app::callbacks::alerting::outage::router::RouterOutagePorts;
use crate::cost_service::deployment::{CUSTOM_LLM_PROVIDER, CostInputs, calculate, cost_request};
use crate::state::ServerState;

// the text handler's post_call keeps the SDK's own dump on the logging object, before TextCompletionResponse fills its defaults
pub(super) struct DumpLog<'call> {
    pub(super) logging: Option<&'call Mutex<LoggingState>>,
}

impl CompletionLogger for DumpLog<'_> {
    fn pre_call(&mut self, record: PreCallRecord) -> Result<(), PrePostError> {
        TracingCompletionLog.pre_call(record)
    }

    fn post_call(&mut self, record: PostCallRecord) {
        let Some(logging) = self.logging else {
            return;
        };
        let Ok(original) = serde_json::from_value::<Json>(record.original_response) else {
            return;
        };
        let mut state = logging.lock().unwrap_or_else(PoisonError::into_inner);
        let details = &mut state.model_call_details;
        details.insert("original_response".to_owned(), original);
    }

    fn stream_defaults(&self) -> StreamDefaults {
        TracingCompletionLog.stream_defaults()
    }
}

// the chat answer's hidden params the text answer copies: completion() names the provider and the aws region, and the handler keeps the raw and projected headers
pub(super) fn bridged_hidden(
    upstream: &HeaderMap,
    deployment: &ChatDeployment,
    server: &ServerState,
) -> JsonObject {
    let mut hidden = JsonObject::new();
    let provider = Json::Text(Provider::slug(deployment).to_owned());
    hidden.insert(CUSTOM_LLM_PROVIDER.to_owned(), provider);
    // completion() reads the deployment's own aws_region_name, never the AWS_REGION_NAME environment
    let explicit = &server.config.sections.bedrock_settings.embedding_targets;
    let rows = &server.executor.deployments;
    // a reservation shares its public row's generated id, so the group tells them apart
    let slot = rows.iter().position(|row| {
        row.model_id == deployment.model_id && row.model_group == deployment.model_group
    });
    let region = slot.and_then(|index| explicit.get(index)?.0.clone());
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

// the router hands the call its deployment's options under the ones the request names, and a null one leaves the option in place
fn pricing_params(deployment: &ChatDeployment, data: &JsonMap) -> Option<JsonObject> {
    let mut params = transcode::<_, JsonObject>(&deployment.request_params).ok()?;
    let asked = transcode::<_, JsonObject>(data).ok()?;
    params.extend(
        asked
            .into_iter()
            .filter(|(_, value)| !matches!(value, Json::Null)),
    );
    Some(params)
}

// _response_cost_calculator prices with the deployment's own rates over the logging object's start and end, which the router hands the call among its litellm_params
pub(super) async fn deployment_cost(
    server: &ServerState,
    logged: &mut Json,
    deployment: &ChatDeployment,
    data: &JsonMap,
    times: CallTimes,
) {
    let rows = &server.executor.deployments;
    let slot = rows.iter().position(|row| {
        row.model_id == deployment.model_id && row.model_group == deployment.model_group
    });
    let (Some(slot), Some(params)) = (slot, pricing_params(deployment, data)) else {
        return;
    };
    let (start, end) = (Moment::DateTime(times.start), Moment::DateTime(times.end));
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
        let call = CallType::AtextCompletion;
        let mut bill = cost_request(deployment, hidden, &inputs, &empty, call);
        bill.logging.timing = Some(ResponseTiming {
            start_time: Some(&start),
            end_time: Some(&end),
            now: &end,
        });
        Box::pin(calculate(server, slot, bill)).await
    };
    if let Some(priced) = cost
        && let Json::Object(fields) = logged
        && let Some(Json::Object(hidden)) = fields.get_mut("_hidden_params")
    {
        hidden.insert("response_cost".to_owned(), decimal_json(priced.amount));
    }
}
