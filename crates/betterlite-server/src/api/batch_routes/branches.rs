use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_create_route::text_of;
use betterlite_core::api::batch_provider_cancel::BatchProviderCancelInput;
use betterlite_core::api::batch_provider_cancel::service::BatchProviderCancel;
use betterlite_core::api::batch_read_routes::BatchReadIds;
use betterlite_core::api::batch_read_routes::input::batch_id_from_file_id;
use betterlite_core::api::batch_route_support::runner::DATABASE_REQUIRED_MESSAGE;
use betterlite_core::api::batch_routes::cancel_input;
use betterlite_core::api::batch_routes::{
    BatchCancelPlan, BatchCancelProviders, MODEL_OPERATION_CONTEXT, plan, routed_cancel_data,
};
use betterlite_core::api::executed_batch_input::row::batch_error;
use betterlite_core::api::file_routing_ids::batch::encode_batch_response_ids;
use betterlite_core::api::file_routing_ids::routing::get_original_file_id;
use betterlite_core::api::model_credentials::prepare_data_with_credentials;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::batches::records::BatchObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::router_batch_calls::{BatchCall, RouterBatchCalls};
use betterlite_sdk::router_call_contract::GenericOutcome;
use chrono::Utc;
use std::sync::Arc;

use super::Call;
use crate::api::batch_create_route::answer::split_answer;
use crate::api::batch_create_route::failure::{detail_error, raised};
use crate::api::batch_create_route::provider::{batch_transport, generic_status};
use crate::api::fine_tuning_routes::ports::TuningError;
use crate::api::vector_file_resolution::{header_text, last_query_value};

const PROVIDER: &str = "custom_llm_provider";
const ROUTER_MISSING: &str = "LLM Router not initialized. Ensure models added to proxy.";
const MISSING_MODEL_ID: &str = "Invalid LiteLLM managed batch ID. Missing model_id.";

// the batch a branch cancelled and the hidden params its headers read
pub(super) struct BatchCancelled {
    pub(super) batch: BatchObject,
    pub(super) hidden: JsonMap,
}

// cancel_batch's branches in its own order; only the provider branch pops the body's custom_llm_provider
pub(super) async fn execute(
    call: &Call<'_>,
    ids: &BatchReadIds,
    data: &mut JsonObject,
) -> Result<BatchCancelled, TuningError> {
    let parts = call.front.parts;
    let query = parts.uri.query();
    let providers = BatchCancelProviders {
        // FastAPI reads cancel_batch's provider parameter from the query on the two routes without a provider segment
        path: call
            .provider
            .clone()
            .or_else(|| last_query_value(query, "provider")),
        body: text_of(data, PROVIDER),
        header: header_text(&parts.headers, "custom-llm-provider"),
        query: last_query_value(query, PROVIDER),
    };
    match plan(ids, providers) {
        BatchCancelPlan::Model { model } => Box::pin(by_model(call, data, &model)).await,
        BatchCancelPlan::Executed => Err(executed(call)),
        BatchCancelPlan::Router { unified, model_id } => {
            let router = serving_router(call).ok_or_else(|| detail_error(500, &ROUTER_MISSING))?;
            let deployment = model_id.ok_or_else(|| detail_error(400, &MISSING_MODEL_ID))?;
            Box::pin(routed(router, data, &unified, &deployment)).await
        }
        BatchCancelPlan::Provider {
            requested,
            provider,
        } => Box::pin(by_provider(call, data, requested.as_deref(), &provider)).await,
    }
}

// LiteLLM's llm_router is None without a model list, which the route reads as no deployments
fn serving_router<'call>(call: &Call<'call>) -> Option<&'call RouterBatchCalls> {
    let route = call.route;
    route
        .router
        .as_ref()
        .filter(|_router| !route.server.executor.deployments.is_empty())
}

// scenario 1: the id names its model, whose credentials cancel the batch and whose name the answer's ids carry
async fn by_model(
    call: &Call<'_>,
    data: &mut JsonObject,
    model: &str,
) -> Result<BatchCancelled, TuningError> {
    let route = call.route;
    let credentials = route
        .access
        .credentials(call.front.principal, model, MODEL_OPERATION_CONTEXT)
        .await?;
    let original_batch_id = get_original_file_id(call.front.batch_id);
    let _snapshot =
        prepare_data_with_credentials(data, &credentials, Some(original_batch_id.as_str()), false);
    batch_id_from_file_id(data, &original_batch_id);
    let provider =
        text_of(&credentials, PROVIDER).ok_or_else(|| raised(&format!("'{PROVIDER}'"), None))?;
    let cancelled = Box::pin(route.provider.cancel(data, &provider)).await;
    let mut batch = cancelled.map_err(|error| raised(&error, error.status()))?;
    encode_batch_response_ids(&mut batch, model);
    tracing::debug!("Cancelled batch using model: {model}, original_id: {original_batch_id}");
    // acancel_batch is no @client call, so the batch it answers carries no hidden params
    Ok(BatchCancelled {
        batch,
        hidden: JsonMap::new(),
    })
}

// the executed batch runner's factory wants the ManagedBatchStore hook, which this build never installs, so it raises before any row is read
fn executed(call: &Call<'_>) -> TuningError {
    let exception = if serving_router(call).is_some() {
        batch_error(400, DATABASE_REQUIRED_MESSAGE)
    } else {
        batch_error(500, ROUTER_MISSING)
    };
    TuningError::Proxy(Box::new(exception))
}

// any other unified id: Router.acancel_batch(**data) on the id's deployment, whose answer keeps the decoded id and that deployment
async fn routed(
    router: &RouterBatchCalls,
    data: &mut JsonObject,
    unified: &str,
    model_id: &str,
) -> Result<BatchCancelled, TuningError> {
    routed_cancel_data(data, unified, model_id).map_err(|error| raised(&error, None))?;
    // acancel_batch(**data) binds the data's model to its own parameter, so no deployment call sees it
    let mut request = data.clone();
    request.shift_remove("model");
    let answered = Box::pin(router.batch_call(BatchCall::Cancel, model_id, request)).await;
    let outcome = answered.map_err(|error| raised(&error, generic_status(&error)))?;
    let GenericOutcome::Json(answer) = outcome else {
        return Err(raised(&"acancel_batch answered with no batch", None));
    };
    let (batch, mut hidden) = split_answer(&answer).map_err(|error| raised(&error, None))?;
    let unified_batch_id = JsonValue::String(unified.to_owned());
    hidden.insert(String::from("unified_batch_id"), unified_batch_id);
    let named = hidden
        .get("model_id")
        .is_some_and(|value| value.as_str().is_some_and(|id| !id.is_empty()));
    if !named && !model_id.is_empty() {
        hidden.insert(
            String::from("model_id"),
            JsonValue::String(model_id.to_owned()),
        );
    }
    Ok(BatchCancelled { batch, hidden })
}

// scenario 3: the body's provider leaves the data, then the batch id; the team's credentials, the unservable-fallback 404, then the provider's own environment
async fn by_provider(
    call: &Call<'_>,
    data: &mut JsonObject,
    requested: Option<&str>,
    provider: &str,
) -> Result<BatchCancelled, TuningError> {
    let route = call.route;
    data.shift_remove(PROVIDER);
    data.shift_remove("batch_id");
    let mut request = route
        .access
        .provider_args(call.front.principal, provider, data.clone())?;
    route
        .access
        .unservable(request.key.as_ref(), requested, &call.not_found)?;
    // CancelBatchRequest(batch_id=batch_id, **data): the cancel gets the id back, the hooks' data keeps it out
    let batch_id = Json::Text(call.front.batch_id.to_owned());
    request.fields.insert(String::from("batch_id"), batch_id);
    let mut input =
        cancel_input(&request.fields, provider).map_err(|error| raised(&error, None))?;
    if let BatchProviderCancelInput::Cancel(target) = &mut input {
        target.params.api_key = request.key;
    }
    let limits = ApiLimits::default();
    let service = BatchProviderCancel {
        clock: Arc::new(|| Utc::now().timestamp()),
        dispatch: batch_transport(&route.server, limits),
        limits,
        settings: route.server.config.sections.batch_provider_cancel.clone(),
        secrets: route.server.shared.live_secrets.clone(),
    };
    let cancelled = Box::pin(service.run(&input)).await;
    let answer = cancelled.map_err(|error| raised(&error, error.status()))?;
    Ok(BatchCancelled {
        batch: answer.batch,
        hidden: JsonMap::new(),
    })
}
