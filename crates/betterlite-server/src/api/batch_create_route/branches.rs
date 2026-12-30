use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_core::api::batch_create_route::{
    BatchCreatePlan, BatchCreateRouteResult, EMBEDDED_OPERATION_CONTEXT, MODEL_OPERATION_CONTEXT,
    single_target, text_of,
};
use betterlite_core::api::batch_route_support::input::{
    BatchRouteSupportInput, CreateProviderBatchCall,
};
use betterlite_core::api::batch_route_support::provider::ProviderBatchCreate as _;
use betterlite_core::api::batch_route_support::result::BatchRouteSupportResult;
use betterlite_core::api::batch_route_support::service::{BatchRouteSupport, PORT_DEADLINE};
use betterlite_core::api::executed_batch_input::provider::resolve_executed_provider;
use betterlite_core::api::file_credentials::routing::authorize_model_for_key;
use betterlite_core::api::file_routing_ids::batch::encode_batch_response_ids;
use betterlite_core::api::file_routing_ids::routing::get_original_file_id;
use betterlite_core::api::model_credentials::prepare_data_with_credentials;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::batches::records::BatchObject;

use secrecy::SecretString;

use super::Call;
use super::failure::{detail_error, raised, route_error, router_error, support_error};
use super::provider::{RouterCreate, RouterCreateError};
use crate::api::file_content_route::ports::CatalogSlot as _;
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
        } => Box::pin(by_provider(call, &data, requested.as_deref(), &provider)).await,
    }
}

// scenario 1: the input file id carries its model, so the batch and its file ids carry it too
async fn embedded(
    call: &Call<'_>,
    mut data: JsonObject,
    model: &str,
    input_file_id: &str,
) -> Result<BatchObject, TuningError> {
    let credentials = call
        .route
        .access
        .credentials(call.principal, model, EMBEDDED_OPERATION_CONTEXT)
        .await?;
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
    let access = &route.access;
    let installed = access.catalog.current();
    authorize_model_for_key(installed.as_deref(), &access.grants, model, call.principal)
        .await
        .map_err(|exception| TuningError::Proxy(Box::new(exception)))?;
    data.insert("model".to_owned(), Json::Text(model.to_owned()));
    let routed = route.router.is_some() && !route.server.executor.deployments.is_empty();
    let Some(catalog) = installed.filter(|_catalog| routed) else {
        return Err(detail_error(500, &RouterCreateError::Missing));
    };
    let probe = &route.probe;
    let executed =
        resolve_executed_provider(&*catalog, model, team_id(call.key), probe, call.resolution)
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
    let credentials = call
        .route
        .access
        .credentials(call.principal, model, MODEL_OPERATION_CONTEXT)
        .await?;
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
    data: &JsonObject,
    requested: Option<&str>,
    provider: &str,
) -> Result<BatchObject, TuningError> {
    let route = call.route;
    let args = route.access.provider_args(call.principal, provider, data)?;
    let message = format!(
        "No such File object: {}",
        text_of(data, "input_file_id").unwrap_or_default()
    );
    route
        .access
        .unservable(args.key.as_ref(), requested, &message)?;
    create_direct(call, &args.fields, provider, args.key).await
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
    create_direct(call, &data, &provider, None).await
}

async fn create_direct(
    call: &Call<'_>,
    data: &JsonObject,
    provider: &str,
    key: Option<SecretString>,
) -> Result<BatchObject, TuningError> {
    Box::pin(
        call.route
            .provider
            .create(data, provider, call.resolution, key),
    )
    .await
    .map_err(|error| raised(&error, Some(error.status())))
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
    let support = BatchRouteSupport {
        settings: &route.server.config.sections.batch_route_support,
        provider: &port,
        files: None,
        probe: &route.probe,
        resolution: call.resolution,
        clock: &route.clock,
        limits: route.provider.limits,
        deadline: PORT_DEADLINE,
    };
    Box::pin(support.run(input)).await.map_err(support_error)
}
