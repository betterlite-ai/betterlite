mod branches;
mod managed;
mod provider;
mod tests;

use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::http::request::Parts;
use axum::response::Response;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::batch_read_routes::BatchReadIds;
use betterlite_core::api::executed_batch_input::row::batch_error;
use betterlite_core::api::file_credentials::routing::authorize_model_for_key;
use betterlite_core::api::file_upload_options::error::ResourceKind;
use betterlite_core::api::file_upload_options::managed::validate_managed_id;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::router_batch_retrieve::RouterBatchRetrieve;
use betterlite_sdk::router_call_contract::GenericCallExecutor;
use serde::Deserialize;

use self::provider::ProviderRead;
use super::batch_create_route::access::ModelAccess;
use super::batch_create_route::failure::{managed_error, pre_call_error, raised};
use super::batch_create_route::provider::BatchExecutor;
use super::batch_create_route::reply::BatchReply;
use super::fine_tuning_reply;
use super::fine_tuning_routes::ports::TuningError;
use crate::api::file_content_route::ports::CatalogSlot as _;
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::router_calls::batch_retrieve::batch_retrieve;
use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::default_management_auth;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput};
use crate::state::ServerState;

const VERSION: &str = env!("CARGO_PKG_VERSION");
pub(crate) const BATCHES_PATH: &str = "/batches/{*batch_id}";
pub(crate) const V1_BATCHES_PATH: &str = "/v1/batches/{*batch_id}";
pub(crate) const PROVIDER_BATCHES_PATH: &str = "/{provider}/v1/batches/{*batch_id}";

// What retrieve_batch reads besides the request: the pre-call step, the credential catalog, the router and the one provider read
pub(crate) struct BatchReadRouteState {
    server: Arc<ServerState>,
    pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
    access: ModelAccess,
    router: Option<RouterBatchRetrieve>,
    provider: Arc<ProviderRead>,
}

impl BatchReadRouteState {
    pub(crate) fn new(server: &Arc<ServerState>) -> Self {
        let provider = Arc::new(ProviderRead::new(server));
        let executor: Arc<dyn GenericCallExecutor> = Arc::new(BatchExecutor {
            provider: Arc::clone(&provider),
        });
        let router = batch_retrieve(server, executor)
            .inspect_err(|error| tracing::warn!(%error, "the batch retrieve router did not build"))
            .ok();
        Self {
            server: Arc::clone(server),
            pre_call: pre_call_step(server),
            access: ModelAccess::new(server),
            router,
            provider,
        }
    }
}

// the trailing batch_id capture keeps its slashes; only the provider alias has a provider segment
#[derive(Debug, Deserialize)]
pub(crate) struct ReadPath {
    provider: Option<String>,
    batch_id: String,
}

// GET /batches/{batch_id}, /v1/batches/{batch_id} and /{provider}/v1/batches/{batch_id}
pub(crate) async fn retrieve(
    State(route): State<Arc<BatchReadRouteState>>,
    Path(path): Path<ReadPath>,
    request: Request,
) -> Response {
    let Some(context) = request.extensions().get::<AuthContext>().cloned() else {
        return fine_tuning_reply::unauthenticated();
    };
    let Ok(key) = default_management_auth(context.principal.source_key.0.as_ref()) else {
        return fine_tuning_reply::unauthenticated();
    };
    let (parts, _body) = request.into_parts();
    let not_found = format!("No batch found with id '{}'.", path.batch_id);
    let call = Call {
        route: &route,
        principal: &context.principal,
        key: &key,
        parts: &parts,
        batch_id: path.batch_id,
        provider: path.provider,
        not_found,
    };
    Box::pin(call.run()).await
}

// one retrieve request: the caller, the request parts and the addressed id every step reads
struct Call<'call> {
    route: &'call BatchReadRouteState,
    principal: &'call Principal,
    key: &'call UserAPIKeyAuth,
    parts: &'call Parts,
    batch_id: String,
    provider: Option<String>,
    // the source message of every "No batch found" 404 this call can answer
    not_found: String,
}

impl Call<'_> {
    // the managed-id requirement runs before the id is decoded and before the pre-call stage
    async fn run(&self) -> Response {
        let sections = &self.route.server.config.sections;
        let require = sections.file_upload_options.require_managed_files;
        let id = Some(self.batch_id.as_str());
        let checked = validate_managed_id(require, id, ResourceKind::Batch, None, self.principal);
        if let Err(error) = checked.await {
            return self
                .reply()
                .fail(&managed_error(&error), JsonMap::new())
                .await;
        }
        let ids = BatchReadIds::of(&self.batch_id);
        let mut fields = JsonMap::new();
        let batch_id = JsonValue::String(self.batch_id.clone());
        fields.insert(String::from("batch_id"), batch_id);
        let input = PreCallInput {
            data: fields,
            request: self.parts,
            key: self.key,
            route_type: RouteType::RetrieveBatch,
            version: Some(VERSION),
            model: None,
            skip_guardrails: false,
        };
        let mut data = match self.route.pre_call.pre_call(input).await {
            Ok(output) => output.data,
            Err(error) => {
                return self
                    .reply()
                    .fail(&pre_call_error(error.failure), error.data)
                    .await;
            }
        };
        match Box::pin(self.retrieved(&ids, &mut data)).await {
            Ok(response) => response,
            Err(error) => self.reply().fail(&error, data).await,
        }
    }

    // the unified id's model check, the executed-batch 404, the provider branch, then the hooks and headers
    async fn retrieved(
        &self,
        ids: &BatchReadIds,
        data: &mut JsonMap,
    ) -> Result<Response, TuningError> {
        if let Some(model_id) = &ids.unified_model_id {
            self.authorize(model_id).await?;
        }
        // without the managed_files hook the managed-object lookup answers nothing, so an executed batch is never found
        if ids.executed {
            let exception = batch_error(404, &self.not_found);
            return Err(TuningError::Proxy(Box::new(exception)));
        }
        let mut fields: JsonObject = transcode(&*data).map_err(|error| raised(&error, None))?;
        let outcome = Box::pin(branches::execute(self, ids, &mut fields)).await;
        *data = transcode(&fields).map_err(|error| raised(&error, None))?;
        let read = outcome?;
        // update_batch_in_database returns before any write without the managed_files hook
        let answer: JsonValue = transcode(&read.batch).map_err(|error| raised(&error, None))?;
        let reply = self.reply();
        let mut body = reply.hooked(data, answer).await?;
        if ids.unified_batch_id.is_some() {
            managed::ensure_file_ids(&self.route.server, &mut body).await;
        }
        reply.answered(data, body, &read.hidden).await
    }

    // Router.resolve_model_name_from_model_id, falling back to the id, then authorize_model_for_key
    async fn authorize(&self, model_id: &str) -> Result<(), TuningError> {
        let resolved = self.route.server.shared.router.get().and_then(|router| {
            let snapshot = router.catalog_snapshot();
            let indexes = router.indexes_snapshot();
            let queries = router.catalog_queries(&snapshot, &indexes);
            queries.lookup.resolve_model_name(Some(model_id)).ok()?
        });
        let model = resolved.as_deref().unwrap_or(model_id);
        let access = &self.route.access;
        let catalog = access.catalog.current();
        authorize_model_for_key(catalog.as_deref(), &access.grants, model, self.principal)
            .await
            .map_err(|exception| TuningError::Proxy(Box::new(exception)))
    }

    fn reply(&self) -> BatchReply<'_> {
        BatchReply {
            server: &self.route.server,
            key: self.key,
            parts: self.parts,
        }
    }
}
