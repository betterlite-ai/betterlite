use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_lists::wildcard::ExpansionContext;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::batch_create_route::text_of;
use betterlite_core::api::batch_read_routes::input::model_read_data;
use betterlite_core::api::batch_read_routes::{
    BatchReadIds, BatchReadPlan, BatchReadProviders, MODEL_OPERATION_CONTEXT, plan,
};
use betterlite_core::api::file_credentials::accounting::{
    add_deployment_model_info, add_internal_model_credentials,
};
use betterlite_core::api::file_routing_ids::batch::encode_batch_response_ids;
use betterlite_core::api::file_routing_ids::routing::get_original_file_id;
use betterlite_core::api::model_credentials::{apply_team_trusted, prepare_data_with_credentials};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::vertex_service_bindings::SLOT;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::batches::records::BatchObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::router_batch_retrieve::BatchRetrieveError;
use secrecy::ExposeSecret as _;

use super::Call;
use crate::api::batch_create_route::access::ModelAccess;
use crate::api::batch_create_route::answer::{hidden_params, split_answer};
use crate::api::batch_create_route::failure::{detail_error, raised};
use crate::api::batch_create_route::provider::generic_status;
use crate::api::batch_list_route::credentials::NoProviders;
use crate::api::file_content_route::catalog::vertex_fields;
use crate::api::file_content_route::ports::CatalogSlot as _;
use crate::api::fine_tuning_routes::ports::TuningError;
use crate::api::vector_file_resolution::{header_text, last_query_value};
use crate::state::ServerState;

const PROVIDER: &str = "custom_llm_provider";
const ROUTER_MISSING: &str = "LLM Router not initialized. Ensure models added to proxy.";

// the batch a branch read and the hidden params its headers read
pub(super) struct BatchRead {
    pub(super) batch: BatchObject,
    pub(super) hidden: JsonMap,
}

// retrieve_batch's branches in its own order
pub(super) async fn execute(
    call: &Call<'_>,
    ids: &BatchReadIds,
    data: &mut JsonObject,
) -> Result<BatchRead, TuningError> {
    let sections = &call.route.server.config.sections;
    let query = call.front.parts.uri.query();
    let providers = BatchReadProviders {
        // FastAPI reads retrieve_batch's provider parameter from the query on the two routes without a provider segment
        path: call
            .provider
            .clone()
            .or_else(|| last_query_value(query, "provider")),
        header: header_text(&call.front.parts.headers, "custom-llm-provider"),
        query: last_query_value(query, PROVIDER),
    };
    match plan(ids, sections.batch_read_routes.loadbalancing, providers) {
        BatchReadPlan::Model { model } => Box::pin(by_model(call, data, &model)).await,
        BatchReadPlan::Router => Box::pin(routed(call, ids, data)).await,
        BatchReadPlan::Provider {
            requested,
            provider,
        } => Box::pin(by_provider(call, data, requested.as_deref(), &provider)).await,
    }
}

// scenario 1: the id names its model, whose credentials read the batch and whose name the answer's ids carry
async fn by_model(
    call: &Call<'_>,
    data: &mut JsonObject,
    model: &str,
) -> Result<BatchRead, TuningError> {
    let route = call.route;
    let access = &route.access;
    let credentials = access
        .credentials(call.front.principal, model, MODEL_OPERATION_CONTEXT)
        .await?;
    let original_batch_id = get_original_file_id(call.front.batch_id);
    let _snapshot =
        prepare_data_with_credentials(data, &credentials, Some(original_batch_id.as_str()), false);
    model_read_data(data, &original_batch_id, model).map_err(|error| raised(&error, None))?;
    add_deployment_model_info(data, access.catalog.current().as_deref(), model)
        .map_err(|error| raised(&error, None))?;
    let provider =
        text_of(&credentials, PROVIDER).ok_or_else(|| raised(&format!("'{PROVIDER}'"), None))?;
    let read = Box::pin(route.provider.read(data, &provider, None)).await;
    let mut batch = read.map_err(|error| raised(&error, error.status()))?;
    encode_batch_response_ids(&mut batch, model);
    tracing::debug!("Retrieved batch using model: {model}, original_id: {original_batch_id}");
    let hidden = transcode(&hidden_params(data, &provider, Some(model)))
        .map_err(|error| raised(&error, None))?;
    Ok(BatchRead { batch, hidden })
}

// a unified id or the load-balancing flag: Router.aretrieve_batch(**data), the unified id's deployment in the headers
async fn routed(
    call: &Call<'_>,
    ids: &BatchReadIds,
    data: &mut JsonObject,
) -> Result<BatchRead, TuningError> {
    let route = call.route;
    let router = route
        .router
        .as_ref()
        .filter(|_router| !route.server.executor.deployments.is_empty())
        .ok_or_else(|| detail_error(500, &ROUTER_MISSING))?;
    if ids.unified_batch_id.is_some() {
        // the deployment snapshot only feeds batch cost accounting, which this build does not run
        let model_id = ids.unified_model_id.as_deref();
        let _snapshot = add_internal_model_credentials(
            data,
            route.access.catalog.current().as_deref(),
            model_id,
        );
    }
    // aretrieve_batch(**data) binds the data's model to its own parameter, so no deployment call sees it
    let mut request = data.clone();
    let model = text_of(&request, "model");
    request.shift_remove("model");
    let answered = Box::pin(router.aretrieve_batch(model.as_deref(), request)).await;
    let answer = answered.map_err(|error| retrieve_error(&error))?;
    let (batch, mut hidden) = split_answer(&answer).map_err(|error| raised(&error, None))?;
    if let Some(model_id) = ids.unified_model_id.as_ref().filter(|id| !id.is_empty()) {
        hidden.insert(
            String::from("model_id"),
            JsonValue::String(model_id.clone()),
        );
    }
    Ok(BatchRead { batch, hidden })
}

// scenario 3: the team's provider credentials, the unservable-fallback 404, then the provider's own environment
async fn by_provider(
    call: &Call<'_>,
    data: &JsonObject,
    requested: Option<&str>,
    provider: &str,
) -> Result<BatchRead, TuningError> {
    let route = call.route;
    let args = route
        .access
        .provider_args(&route.server, call.front.principal, provider, data)?;
    route.access.unservable(&args, requested, &call.not_found)?;
    let read = Box::pin(route.provider.read(&args, provider, None)).await;
    let batch = read.map_err(|error| raised(&error, error.status()))?;
    let model = text_of(data, "model");
    let hidden = transcode(&hidden_params(data, provider, model.as_deref()))
        .map_err(|error| raised(&error, None))?;
    Ok(BatchRead { batch, hidden })
}

// Router.aretrieve_batch raises the exception its deployment raised, with that exception's status
fn retrieve_error(error: &BatchRetrieveError) -> TuningError {
    let status = match error {
        BatchRetrieveError::Attempt(failure) => generic_status(failure),
        BatchRetrieveError::Models(_)
        | BatchRetrieveError::Healthy(_)
        | BatchRetrieveError::Empty
        | BatchRetrieveError::NoBatch
        | BatchRetrieveError::MissingModel(_) => None,
    };
    raised(error, status)
}

impl ModelAccess {
    // Hooks and response headers read the original data even if the provider fails.
    pub(in crate::api) fn provider_args(
        &self,
        server: &ServerState,
        principal: &Principal,
        provider: &str,
        data: &JsonObject,
    ) -> Result<JsonObject, TuningError> {
        let mut args = data.clone();
        args.shift_remove(SLOT);
        if provider == "vertex_ai" {
            // Only an authorized catalog result can supply the deployment id.
            let mut selected = JsonObject::new();
            self.apply_team(&mut selected, principal, provider)?;
            if let Some(Json::Text(id)) = selected.get(SLOT) {
                let mut fields = vertex_fields(&server.shared, id).map_err(TuningError::Proxy)?;
                fields.shift_remove("model");
                for key in [
                    "api_base",
                    "vertex_project",
                    "vertex_location",
                    "vertex_credentials",
                ] {
                    args.shift_remove(key);
                }
                let _snapshot = prepare_data_with_credentials(&mut args, &fields, None, false);
            }
        } else {
            self.team_options(&mut args, principal, provider)?;
        }
        Ok(args)
    }

    fn team_options(
        &self,
        args: &mut JsonObject,
        principal: &Principal,
        provider: &str,
    ) -> Result<(), TuningError> {
        let snapshot = CredentialSnapshot::new(Vec::new());
        let expansion = ExpansionContext {
            providers: &NoProviders,
            credentials: &snapshot,
            deployments: None,
        };
        let catalog = self.catalog.current();
        let trusted = apply_team_trusted(args, catalog.as_deref(), principal, provider, &expansion)
            .map_err(|error| raised(&error, None))?;
        if let Some(key) = trusted.and_then(|mut pins| pins.values.remove("api_key")) {
            args.insert(
                "api_key".to_owned(),
                Json::Text(key.expose_secret().to_owned()),
            );
        }
        Ok(())
    }
}
