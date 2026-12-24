use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_lists::wildcard::ExpansionContext;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_core::api::batch_create_route::{
    BatchCreatePlan, BatchCreateRouteResult, EMBEDDED_OPERATION_CONTEXT, MODEL_OPERATION_CONTEXT,
    single_target, text_of,
};
use betterlite_core::api::batch_route_support::fallback::check_fallback_unservable;
use betterlite_core::api::batch_route_support::input::{
    BatchRouteSupportInput, CreateProviderBatchCall,
};
use betterlite_core::api::batch_route_support::provider::ProviderBatchCreate as _;
use betterlite_core::api::batch_route_support::result::BatchRouteSupportResult;
use betterlite_core::api::batch_route_support::service::{BatchRouteSupport, PORT_DEADLINE};
use betterlite_core::api::executed_batch_input::provider::resolve_executed_provider;
use betterlite_core::api::file_credentials::routing::{
    authorize_model_for_key, authorized_credentials,
};
use betterlite_core::api::file_credentials::team::apply_team_credentials;
use betterlite_core::api::file_routing_ids::batch::encode_batch_response_ids;
use betterlite_core::api::file_routing_ids::routing::get_original_file_id;
use betterlite_core::api::model_credentials::{
    CredentialSource as _, prepare_data_with_credentials,
};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::batches::records::BatchObject;
use secrecy::{ExposeSecret as _, SecretString};

use super::Call;
use super::failure::{
    credentials_error, detail_error, raised, route_error, router_error, support_error,
};
use super::provider::{RouterCreate, RouterCreateError};
use crate::api::batch_list_route::credentials::NoProviders;
use crate::api::fine_tuning_routes::ports::TuningError;

const PROVIDER: &str = "custom_llm_provider";

// create_batch's branches in its own order, each answering the batch it created
pub(super) async fn execute(
    call: &Call<'_>,
    planned: BatchCreateRouteResult,
) -> Result<BatchObject, TuningError> {
    let BatchCreateRouteResult { data, plan } = planned;
    match plan {
        BatchCreatePlan::EmbeddedModel {
            model,
            input_file_id,
        } => Box::pin(embedded(call, data, &model, &input_file_id)).await,
        BatchCreatePlan::Router { .. } => Box::pin(routed(call, &data)).await,
        BatchCreatePlan::Managed {
            targets,
            input_file_id,
            unified_file_id,
        } => {
            let model = single_target(&targets).map_err(|error| route_error(&error))?;
            let files = (input_file_id, unified_file_id);
            Box::pin(managed(call, data, model, files)).await
        }
        BatchCreatePlan::Model { model } => Box::pin(by_model(call, data, &model)).await,
        BatchCreatePlan::Provider {
            requested,
            provider,
        } => Box::pin(by_provider(call, data, requested.as_deref(), &provider)).await,
    }
}

// scenario 1: the input file id carries its model, so the batch and its file ids carry it too
async fn embedded(
    call: &Call<'_>,
    mut data: JsonObject,
    model: &str,
    input_file_id: &str,
) -> Result<BatchObject, TuningError> {
    let credentials = model_credentials(call, model, EMBEDDED_OPERATION_CONTEXT).await?;
    data.insert(
        "input_file_id".to_owned(),
        Json::Text(get_original_file_id(input_file_id)),
    );
    let mut batch = Box::pin(create_with(call, data, &credentials)).await?;
    let original_batch_id = batch.id.clone();
    encode_batch_response_ids(&mut batch, model);
    tracing::debug!(
        "Created batch using model: {model}, original_batch_id: {original_batch_id}, encoded: {}",
        batch.id
    );
    input_file_id.clone_into(&mut batch.input_file_id);
    Ok(batch)
}

// enable_loadbalancing_on_batch_endpoints: the deprecated Router.acreate_batch(**data) branch, the body's model naming the group
async fn routed(call: &Call<'_>, data: &JsonObject) -> Result<BatchObject, TuningError> {
    let port = RouterCreate {
        router: call.route.router.as_ref(),
    };
    let request = transcode(data).map_err(|error| raised(&error, None))?;
    let created = Box::pin(port.create_batch(request)).await;
    created.map_err(|error| router_error(&error))
}

// a managed input file names one target model, whose deployment creates the batch
async fn managed(
    call: &Call<'_>,
    mut data: JsonObject,
    model: &str,
    files: (String, String),
) -> Result<BatchObject, TuningError> {
    let route = call.route;
    authorize_model_for_key(Some(&route.catalog), &route.grants, model, call.principal)
        .await
        .map_err(|exception| TuningError::Proxy(Box::new(exception)))?;
    data.insert("model".to_owned(), Json::Text(model.to_owned()));
    if route.router.is_none() || route.server.executor.deployments.is_empty() {
        return Err(detail_error(500, &RouterCreateError::Missing));
    }
    let context = route.provider.tables.context();
    let probe = &route.probe;
    let executed =
        resolve_executed_provider(&route.catalog, model, team_id(call.key), probe, &context)
            .await
            .map_err(|exception| TuningError::Proxy(Box::new(exception)))?;
    let input = match executed {
        Some(_provider) => BatchRouteSupportInput::ExecutedBatchRunner,
        None => managed_create(&data, files)?,
    };
    match Box::pin(run_support(call, &input)).await? {
        BatchRouteSupportResult::CreatedProviderBatch(created) => Ok(created.batch),
        BatchRouteSupportResult::RequestTags { .. }
        | BatchRouteSupportResult::LitellmMetadataOf { .. }
        | BatchRouteSupportResult::BatchFromDatabase(_)
        | BatchRouteSupportResult::InputFileNeedNotBeManaged
        | BatchRouteSupportResult::OpenaiFallback
        | BatchRouteSupportResult::ResolvedInputFileStorageUrl(_) => {
            Err(raised(&"the managed create answered without a batch", None))
        }
    }
}

// _create_provider_batch_for_managed_file's inputs: the create data and the two ids the answer keeps
fn managed_create(
    data: &JsonObject,
    files: (String, String),
) -> Result<BatchRouteSupportInput, TuningError> {
    let (input_file_id, unified_file_id) = files;
    let create_batch_data = transcode(data).map_err(|error| raised(&error, None))?;
    Ok(BatchRouteSupportInput::CreateProviderBatch {
        call: Box::new(CreateProviderBatchCall {
            create_batch_data,
            input_file_id,
            unified_file_id,
        }),
    })
}

// scenario 2: the body, query or header names the model whose credentials create the batch
async fn by_model(
    call: &Call<'_>,
    data: JsonObject,
    model: &str,
) -> Result<BatchObject, TuningError> {
    let credentials = model_credentials(call, model, MODEL_OPERATION_CONTEXT).await?;
    let check = BatchRouteSupportInput::InputFileMustBeManaged {
        model: model.to_owned(),
        credentials: transcode(&credentials).map_err(|error| raised(&error, None))?,
    };
    Box::pin(run_support(call, &check)).await?;
    let mut batch = Box::pin(create_with(call, data, &credentials)).await?;
    encode_batch_response_ids(&mut batch, model);
    tracing::debug!("Created batch using model: {model}");
    Ok(batch)
}

// scenario 3: the provider's own environment credentials, after the team's provider credentials
async fn by_provider(
    call: &Call<'_>,
    mut data: JsonObject,
    requested: Option<&str>,
    provider: &str,
) -> Result<BatchObject, TuningError> {
    let route = call.route;
    let snapshot = CredentialSnapshot::new(Vec::new());
    let expansion = ExpansionContext {
        providers: &NoProviders,
        credentials: &snapshot,
        deployments: None,
    };
    apply_team_credentials(
        &mut data,
        Some(&route.catalog),
        call.principal,
        provider,
        &expansion,
    )
    .map_err(|error| raised(&error, None))?;
    let api_key = text_of(&data, "api_key").map(SecretString::from);
    let message = format!(
        "No such File object: {}",
        text_of(&data, "input_file_id").unwrap_or_default()
    );
    let settings = &route.server.config.sections.batch_route_support;
    check_fallback_unservable(requested, api_key.as_ref(), settings, &message)
        .map_err(TuningError::Proxy)?;
    let created = Box::pin(route.provider.create(&data, provider)).await;
    created.map_err(|error| raised(&error, Some(error.status())))
}

// get_authorized_credentials_for_model under the caller's grants
async fn model_credentials(
    call: &Call<'_>,
    model: &str,
    operation_context: &str,
) -> Result<JsonObject, TuningError> {
    let route = call.route;
    let authorized = authorized_credentials(
        Some(&route.catalog),
        &route.grants,
        model,
        call.principal,
        operation_context,
    );
    let mut credentials = Box::pin(authorized).await.map_err(credentials_error)?;
    // the catalog keeps deployment keys out of its rows; get_deployment_credentials_with_provider answers with the key
    if let Some(secret) = route.catalog.provider_secret(model, None) {
        let key = Json::Text(secret.expose_secret().to_owned());
        credentials.insert("api_key".to_owned(), key);
    }
    Ok(credentials)
}

// prepare_data_with_credentials, then acreate_batch(custom_llm_provider=credentials["custom_llm_provider"], **data)
async fn create_with(
    call: &Call<'_>,
    mut data: JsonObject,
    credentials: &JsonObject,
) -> Result<BatchObject, TuningError> {
    let provider =
        text_of(credentials, PROVIDER).ok_or_else(|| raised(&format!("'{PROVIDER}'"), None))?;
    let _snapshot = prepare_data_with_credentials(&mut data, credentials, None, false);
    let created = Box::pin(call.route.provider.create(&data, &provider)).await;
    created.map_err(|error| raised(&error, Some(error.status())))
}

// B1112's run for one input, over the router port, the Files API probe and the runner clock
async fn run_support(
    call: &Call<'_>,
    input: &BatchRouteSupportInput,
) -> Result<BatchRouteSupportResult, TuningError> {
    let route = call.route;
    let port = RouterCreate {
        router: route.router.as_ref(),
    };
    let resolution = route.provider.tables.context();
    let support = BatchRouteSupport {
        settings: &route.server.config.sections.batch_route_support,
        provider: &port,
        files: None,
        probe: &route.probe,
        resolution: &resolution,
        clock: &route.clock,
        limits: route.provider.limits,
        deadline: PORT_DEADLINE,
    };
    Box::pin(support.run(input)).await.map_err(support_error)
}
