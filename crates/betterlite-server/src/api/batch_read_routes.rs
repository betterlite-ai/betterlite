mod branches;
pub(in crate::api) mod front;
mod managed;
mod provider;
pub(in crate::api) mod tests;

use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::batch_read_routes::BatchReadIds;
use betterlite_core::api::executed_batch_input::row::batch_error;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::router_batch_retrieve::RouterBatchRetrieve;
use betterlite_sdk::router_call_contract::GenericCallExecutor;
use futures_util::FutureExt as _;
use serde::Deserialize;

use self::front::{BatchIdCall, admitted};
use self::provider::ProviderRead;
use super::batch_create_route::access::ModelAccess;
use super::batch_create_route::failure::raised;
use super::batch_create_route::provider::BatchExecutor;
use super::fine_tuning_routes::ports::TuningError;
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::router_calls::batch_retrieve::batch_retrieve;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::PreCall;
use crate::state::ServerState;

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
    pub(in crate::api) provider: Option<String>,
    pub(in crate::api) batch_id: String,
}

// GET /batches/{batch_id}, /v1/batches/{batch_id} and /{provider}/v1/batches/{batch_id}
pub(crate) async fn retrieve(
    State(route): State<Arc<BatchReadRouteState>>,
    Path(path): Path<ReadPath>,
    request: Request,
) -> Response {
    let (context, key) = match admitted(&request) {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let (parts, _body) = request.into_parts();
    let not_found = format!("No batch found with id '{}'.", path.batch_id);
    let call = Call {
        route: &route,
        front: BatchIdCall {
            server: &route.server,
            pre_call: &*route.pre_call,
            principal: &context.principal,
            key: &key,
            parts: &parts,
            batch_id: &path.batch_id,
        },
        provider: path.provider,
        not_found,
    };
    Box::pin(call.run()).await
}

// one retrieve request: the caller, the request parts and the addressed id every step reads
struct Call<'call> {
    route: &'call BatchReadRouteState,
    front: BatchIdCall<'call>,
    provider: Option<String>,
    // the source message of every "No batch found" 404 this call can answer
    not_found: String,
}

impl Call<'_> {
    async fn run(&self) -> Response {
        let mut data = match self.front.prepared(RouteType::RetrieveBatch).await {
            Ok(data) => data,
            Err(response) => return *response,
        };
        let ids = BatchReadIds::of(self.front.batch_id);
        match Box::pin(self.retrieved(&ids, &mut data)).await {
            Ok(response) => response,
            Err(error) => self.front.reply().fail(&error, data).await,
        }
    }

    // the unified id's model check, the executed-batch 404, the provider branch, then the hooks and headers
    async fn retrieved(
        &self,
        ids: &BatchReadIds,
        data: &mut JsonMap,
    ) -> Result<Response, TuningError> {
        if let Some(model_id) = &ids.unified_model_id {
            let access = &self.route.access;
            access
                .authorize_deployment(self.front.principal, model_id)
                .await?;
        }
        // without the managed_files hook the managed-object lookup answers nothing, so an executed batch is never found
        if ids.executed {
            let exception = batch_error(404, &self.not_found);
            return Err(TuningError::Proxy(Box::new(exception)));
        }
        let mut fields: JsonObject = transcode(&*data).map_err(|error| raised(&error, None))?;
        let outcome = branches::execute(self, ids, &mut fields).boxed().await;
        *data = transcode(&fields).map_err(|error| raised(&error, None))?;
        let read = outcome?;
        // update_batch_in_database returns before any write without the managed_files hook
        let answer: JsonValue = transcode(&read.batch).map_err(|error| raised(&error, None))?;
        let reply = self.front.reply();
        let mut body = reply.hooked(data, answer).await?;
        if ids.unified_batch_id.is_some() {
            managed::ensure_file_ids(&self.route.server, &mut body).await;
        }
        reply.answered(data, body, &read.hidden).await
    }
}
