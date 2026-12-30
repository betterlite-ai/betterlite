pub(super) mod access;
pub(crate) mod answer;
mod branches;
pub(super) mod failure;
mod probe;
pub(super) mod provider;
pub(super) mod reply;
pub(super) mod tests;

use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::http::request::Parts;
use axum::response::Response;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::batch_create_route::metadata::sanitize_metadata;
use betterlite_core::api::batch_create_route::{
    BatchCreateHints, BatchCreateRouteInput, plan, text_of,
};
use betterlite_core::api::executed_batch_input::provider::HttpFilesApiProbe;
use betterlite_core::api::executed_batch_runner::ports::SystemClock;
use betterlite_core::api::file_upload_options::error::ResourceKind;
use betterlite_core::api::file_upload_options::managed::validate_managed_id;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::batches::records::BatchObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::router_batch_create::RouterBatchCreate;
use betterlite_sdk::router_call_contract::GenericCallExecutor;
use futures_util::FutureExt as _;

use self::access::ModelAccess;
use self::failure::{managed_error, missing_param, pre_call_error, raised, route_error};
use self::probe::FilesGetter;
use self::provider::{BatchExecutor, ProviderCreate};
use self::reply::BatchReply;
use super::batch_list_route::request::request_body;
use super::fine_tuning_reply;
use super::fine_tuning_routes::ports::TuningError;
use super::proxy_endpoint_support::is_known_model;
use super::vector_file_resolution::{KeyFacts, header_text, last_query_value};
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::router_calls::batch_create::batch_create;
use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::default_management_auth;
use crate::messages_call::steps::required_param_missing;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput};
use crate::state::ServerState;

const VERSION: &str = env!("CARGO_PKG_VERSION");

// What create_batch reads besides the request: the pre-call step, the router, the credential catalog and the one provider create
pub(crate) struct BatchCreateRouteState {
    server: Arc<ServerState>,
    pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
    access: ModelAccess,
    router: Option<RouterBatchCreate>,
    provider: Arc<ProviderCreate>,
    probe: HttpFilesApiProbe<FilesGetter>,
    clock: SystemClock,
}

impl BatchCreateRouteState {
    pub(crate) fn new(server: &Arc<ServerState>) -> Self {
        let provider = Arc::new(ProviderCreate::new(server));
        let executor: Arc<dyn GenericCallExecutor> = Arc::new(BatchExecutor {
            provider: Arc::clone(&provider),
        });
        let router = batch_create(server, executor)
            .inspect_err(|error| tracing::warn!(%error, "the batch create router did not build"))
            .ok();
        Self {
            server: Arc::clone(server),
            pre_call: pre_call_step(server),
            access: ModelAccess::new(server),
            router,
            provider,
            probe: HttpFilesApiProbe {
                getter: FilesGetter {
                    client: server.shared.client.clone(),
                },
            },
            clock: SystemClock::new(),
        }
    }
}

// POST /batches, /v1/batches and /{provider}/v1/batches
pub(crate) async fn create(
    State(route): State<Arc<BatchCreateRouteState>>,
    provider: Option<Path<String>>,
    request: Request,
) -> Response {
    let Some(context) = request.extensions().get::<AuthContext>().cloned() else {
        return fine_tuning_reply::unauthenticated();
    };
    let Ok(key) = default_management_auth(context.principal.source_key.0.as_ref()) else {
        return fine_tuning_reply::unauthenticated();
    };
    let (parts, body) = request.into_parts();
    let data = match request_body::<JsonObject>(&route.provider.limits, body).await {
        Ok(data) => data,
        Err(response) => return *response,
    };
    tracing::debug!(
        "Request received by LiteLLM:\n{}",
        serde_json::to_string_pretty(&data).unwrap_or_default()
    );
    let snapshot = route.provider.tables.model_cost.load();
    let call = Call {
        resolution: &route.provider.tables.context(&snapshot),
        route: &route,
        principal: &context.principal,
        key: &key,
        parts: &parts,
        provider: provider.map(|Path(name)| name),
    };
    Box::pin(call.run(data)).await
}

// one create request: the caller and the request parts every step reads
struct Call<'call> {
    route: &'call BatchCreateRouteState,
    resolution: &'call ResolutionContext<'call>,
    principal: &'call Principal,
    key: &'call UserAPIKeyAuth,
    parts: &'call Parts,
    provider: Option<String>,
}

impl Call<'_> {
    async fn run(&self, body: JsonObject) -> Response {
        let fields = match transcode::<JsonObject, JsonMap>(&body) {
            Ok(fields) => fields,
            Err(error) => {
                return self
                    .reply()
                    .fail(&raised(&error, None), JsonMap::new())
                    .await;
            }
        };
        let input = PreCallInput {
            data: fields,
            request: self.parts,
            key: self.key,
            route_type: RouteType::CreateBatch,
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
        match Box::pin(self.created(&mut data)).await {
            Ok(response) => response,
            Err(error) => self.reply().fail(&error, data).await,
        }
    }

    // sanitize the metadata, check the required keywords, plan the branch, check the managed id, then create
    async fn created(&self, data: &mut JsonMap) -> Result<Response, TuningError> {
        let mut fields: JsonObject = transcode(&*data).map_err(|error| raised(&error, None))?;
        sanitize_metadata(&mut fields).map_err(|error| route_error(&error))?;
        // data["metadata"] = sanitize_openai_provider_metadata(...) lands in the data the hooks read too
        *data = transcode(&fields).map_err(|error| raised(&error, None))?;
        required_param_missing("acreate_batch", data).map_err(|error| missing_param(&error))?;
        let planned = plan(self.input(fields)?).map_err(|error| route_error(&error))?;
        let input_file_id = text_of(&planned.data, "input_file_id");
        let sections = &self.route.server.config.sections;
        let require = sections.file_upload_options.require_managed_files;
        let id = input_file_id.as_deref();
        validate_managed_id(require, id, ResourceKind::File, None, self.principal)
            .await
            .map_err(|error| managed_error(&error))?;
        let batch = branches::execute(self, planned).boxed().await?;
        self.success(data, &batch).await
    }

    fn input(&self, data: JsonObject) -> Result<BatchCreateRouteInput, TuningError> {
        let facts: KeyFacts = transcode(self.key).map_err(|error| raised(&error, None))?;
        let headers = &self.parts.headers;
        Ok(BatchCreateRouteInput {
            router_model: self.router_model(&data),
            data,
            path_provider: self.provider.clone(),
            header_provider: header_text(headers, "custom-llm-provider"),
            hints: BatchCreateHints {
                query_model: last_query_value(self.parts.uri.query(), "model"),
                header_model: header_text(headers, "x-litellm-model"),
            },
            team_metadata: facts.team_metadata,
        })
    }

    // is_known_model: the body's model when the deprecated load-balancing branch is on and the router serves it
    fn router_model(&self, data: &JsonObject) -> Option<String> {
        let server = &self.route.server;
        if !server
            .config
            .sections
            .batch_create_route
            .batch_loadbalancing
        {
            return None;
        }
        let model = text_of(data, "model")?;
        let router = server.shared.router.get()?;
        let snapshot = router.catalog_snapshot();
        let indexes = router.indexes_snapshot();
        let queries = router.catalog_queries(&snapshot, &indexes);
        let known = is_known_model(Some(&model), Some(&queries.lookup)).unwrap_or(false);
        known.then_some(model)
    }

    // the success hook's answer is the body, with the proxy's custom headers beside it
    async fn success(
        &self,
        data: &mut JsonMap,
        batch: &BatchObject,
    ) -> Result<Response, TuningError> {
        let answer: JsonValue = transcode(batch).map_err(|error| raised(&error, None))?;
        let reply = self.reply();
        let body = reply.hooked(data, answer).await?;
        reply.answered(data, body, &JsonMap::new()).await
    }

    fn reply(&self) -> BatchReply<'_> {
        BatchReply {
            server: &self.route.server,
            key: self.key,
            parts: self.parts,
        }
    }
}
