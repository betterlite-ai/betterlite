mod branches;
mod provider;
mod tests;

use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::batch_read_routes::BatchReadIds;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::router_batch_calls::RouterBatchCalls;
use betterlite_sdk::router_call_contract::GenericCallExecutor;

use self::provider::ProviderCancel;
use super::batch_create_route::access::ModelAccess;
use super::batch_create_route::failure::raised;
use super::batch_create_route::provider::BatchExecutor;
use super::batch_read_routes::ReadPath;
use super::batch_read_routes::front::{BatchIdCall, admitted};
use super::fine_tuning_routes::ports::TuningError;
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::router_calls::batch_cancel::batch_cancel;
use crate::cache_activity_routes::error::method_not_allowed;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::PreCall;
use crate::state::ServerState;

// a catch-all ends its path, so cancel shares retrieve's paths and takes this suffix off the captured id
const CANCEL_SUFFIX: &str = "/cancel";

// What cancel_batch reads besides the request: the pre-call step, the credential catalog, the router and the one provider cancel
pub(crate) struct BatchCancelRouteState {
    server: Arc<ServerState>,
    pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
    access: ModelAccess,
    router: Option<RouterBatchCalls>,
    provider: Arc<ProviderCancel>,
}

impl BatchCancelRouteState {
    pub(crate) fn new(server: &Arc<ServerState>) -> Self {
        let provider = Arc::new(ProviderCancel::new(server));
        let executor: Arc<dyn GenericCallExecutor> = Arc::new(BatchExecutor {
            provider: Arc::clone(&provider),
        });
        let router = batch_cancel(server, executor)
            .inspect_err(|error| tracing::warn!(%error, "the batch cancel router did not build"))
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

// POST /batches/{batch_id}/cancel, /v1/batches/{batch_id}/cancel and /{provider}/v1/batches/{batch_id}/cancel; any other POST there matches only retrieve's GET
pub(crate) async fn cancel(
    State(route): State<Arc<BatchCancelRouteState>>,
    Path(ReadPath {
        provider,
        batch_id: captured,
    }): Path<ReadPath>,
    request: Request,
) -> Response {
    let Some(batch_id) = captured.strip_suffix(CANCEL_SUFFIX) else {
        return method_not_allowed();
    };
    let (context, key) = match admitted(&request) {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let (parts, _body) = request.into_parts();
    let call = Call {
        route: &route,
        front: BatchIdCall {
            server: &route.server,
            pre_call: &*route.pre_call,
            principal: &context.principal,
            key: &key,
            parts: &parts,
            batch_id,
        },
        provider,
        not_found: format!("No batch found with id '{batch_id}'."),
    };
    Box::pin(call.run()).await
}

// one cancel request: the caller, the request parts and the addressed id every step reads
struct Call<'call> {
    route: &'call BatchCancelRouteState,
    front: BatchIdCall<'call>,
    provider: Option<String>,
    // the source message of the unservable fallback's 404
    not_found: String,
}

impl Call<'_> {
    async fn run(&self) -> Response {
        let mut data = match self.front.prepared(RouteType::CancelBatch).await {
            Ok(data) => data,
            Err(response) => return *response,
        };
        let ids = BatchReadIds::of(self.front.batch_id);
        match Box::pin(self.cancelled(&ids, &mut data)).await {
            Ok(response) => response,
            Err(error) => self.front.reply().fail(&error, data).await,
        }
    }

    // the unified id's model check, the branch, then the hooks and headers; the hook's answer is the body whatever it is
    async fn cancelled(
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
        let mut fields: JsonObject = transcode(&*data).map_err(|error| raised(&error, None))?;
        let outcome = Box::pin(branches::execute(self, ids, &mut fields)).await;
        *data = transcode(&fields).map_err(|error| raised(&error, None))?;
        let done = outcome?;
        // update_batch_in_database returns before any write without the managed_files hook
        let answer: JsonValue = transcode(&done.batch).map_err(|error| raised(&error, None))?;
        let reply = self.front.reply();
        let body = reply.hooked(data, answer).await?;
        reply.answered(data, body, &done.hidden).await
    }
}
