mod branches;
mod provider;
mod reply;
mod router;
mod team;
mod tests;

use self::provider::Cancellation;
use super::batch_create_route::access::ModelAccess;
use super::batch_create_route::failure::{managed_error, pre_call_error, raised};
use super::batch_create_route::provider::BatchExecutor;
use super::batch_list_route::request::request_body;
use super::fine_tuning_reply::unauthenticated;
use super::fine_tuning_routes::ports::TuningError;
use super::request_intake::IntakeCaller;
use super::{proxy_endpoint_support, request_setup};
use crate::app::inference::pre_call::pre_call_step;
use crate::management_effects::wrapper::default_management_auth;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput};
use crate::state::ServerState;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_model_lists::parameters::CREDENTIAL_FIELDS;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_read_routes::BatchReadIds;
use betterlite_core::api::batch_routes::{BATCH_ID, PROVIDER};
use betterlite_core::api::file_upload_options::error::ResourceKind;
use betterlite_core::api::file_upload_options::managed::validate_managed_id;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::router_batch_calls::RouterBatchCalls;
use serde::Deserialize;
use std::sync::Arc;

const VERSION: &str = env!("CARGO_PKG_VERSION");

pub(crate) struct CancelState {
    server: Arc<ServerState>,
    access: ModelAccess,
    pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
    provider: Arc<Cancellation>,
    router: Option<RouterBatchCalls>,
}

impl CancelState {
    pub(crate) fn new(server: &Arc<ServerState>) -> Self {
        let provider = Arc::new(Cancellation::new(server));
        let executor = Arc::new(BatchExecutor {
            provider: Arc::clone(&provider),
        });
        let router = if server.executor.deployments.is_empty() {
            None
        } else {
            router::build(server, executor)
                .inspect_err(
                    |error| tracing::warn!(%error, "batch cancellation router unavailable"),
                )
                .ok()
        };
        Self {
            server: Arc::clone(server),
            access: ModelAccess::new(server),
            pre_call: pre_call_step(server),
            provider,
            router,
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct CancelPath {
    provider: Option<String>,
    batch_id: String,
}

pub(crate) async fn cancel(
    State(route): State<Arc<CancelState>>,
    Path(path): Path<CancelPath>,
    caller: IntakeCaller,
    request: Request,
) -> Response {
    let Some(batch_id) = path.batch_id.strip_suffix("/cancel") else {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    };
    let Some(context) = caller.auth.as_ref() else {
        return unauthenticated();
    };
    let principal = &context.principal;
    let Ok(key) = default_management_auth(principal.source_key.0.as_ref()) else {
        return unauthenticated();
    };
    let (parts, body) = request.into_parts();
    let call = Call {
        route: &route,
        key: &key,
        principal,
        parts: &parts,
        batch_id,
        provider: path.provider,
    };
    Box::pin(call.start(&caller, body)).await
}

struct Call<'call> {
    route: &'call CancelState,
    principal: &'call Principal,
    parts: &'call Parts,
    key: &'call UserAPIKeyAuth,
    batch_id: &'call str,
    provider: Option<String>,
}

impl Call<'_> {
    async fn start(&self, caller: &IntakeCaller, body: Body) -> Response {
        let batch_id = self.batch_id;
        let settings = &self.route.server.config.sections;
        let require = settings.file_upload_options.require_managed_files;
        let checked = validate_managed_id(
            require,
            Some(batch_id),
            ResourceKind::Batch,
            None,
            self.principal,
        )
        .await;
        if let Err(error) = checked {
            return self.failure(managed_error(&error), JsonMap::new()).await;
        }
        let ids = BatchReadIds::of(batch_id);
        let mut fields = match request_body(&ApiLimits::default(), body).await {
            Ok(fields) => fields,
            Err(response) => return *response,
        };
        let mut data = JsonMap::new();
        data.insert(BATCH_ID.to_owned(), JsonValue::String(batch_id.to_owned()));
        // Only the provider hint belongs to this route. Never accept a client-selected upstream URL.
        match fields.shift_remove(PROVIDER) {
            None | Some(Json::Null) => {}
            Some(Json::Text(provider)) => {
                data.insert(PROVIDER.to_owned(), JsonValue::String(provider));
            }
            Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
                return self
                    .failure(
                        raised(&"custom_llm_provider must be a string", Some(400)),
                        data,
                    )
                    .await;
            }
        }
        Box::pin(self.run(data, caller, &ids)).await
    }

    async fn run(&self, data: JsonMap, caller: &IntakeCaller, ids: &BatchReadIds) -> Response {
        let input = PreCallInput {
            data,
            request: self.parts,
            key: self.key,
            route_type: RouteType::CancelBatch,
            version: Some(VERSION),
            model: None,
            skip_guardrails: false,
        };
        let mut prepared = match self.route.pre_call.pre_call(input).await {
            Ok(output) => output.data,
            Err(error) => {
                return self
                    .failure(pre_call_error(error.failure), error.data)
                    .await;
            }
        };
        let result = Box::pin(self.process(caller, ids, &mut prepared)).await;
        match result {
            Ok(response) => response,
            Err(error) => self.failure(error, prepared).await,
        }
    }

    async fn process(
        &self,
        caller: &IntakeCaller,
        ids: &BatchReadIds,
        data: &mut JsonMap,
    ) -> Result<Response, TuningError> {
        let body = serde_json::to_vec(&*data).map_err(|error| raised(&error, None))?;
        let prepared = request_setup::prepare(&self.route.server, caller, &body)
            .map_err(|error| raised(&error.message, Some(error.status.as_u16())))?;
        let mut fields = prepared.data;
        let result = Box::pin(self.dispatch(ids, &mut fields)).await;
        // Strip deployment and team credentials before either hook path or custom headers.
        for name in CREDENTIAL_FIELDS
            .into_iter()
            .chain(proxy_endpoint_support::CREDENTIAL_FIELDS)
        {
            fields.shift_remove(name);
        }
        *data = transcode(&fields).map_err(|error| raised(&error, None))?;
        let answer = result?;
        self.success(ids, data, answer).await
    }
}
