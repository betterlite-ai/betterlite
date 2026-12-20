use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use axum::Router;
use axum::extract::{Path, Request, State};
use axum::http::request::Parts;
use axum::response::{ErrorResponse, IntoResponse as _, Response};
use axum::routing::{get, post};
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, readers::team_id};
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoReply, VideoUpload};
use betterlite_core::dispatch::Dispatch;
use betterlite_core::operation::video_create_character::{Routing, VideoCreateCharacterRequest};
use betterlite_core::operation::{CallResult, Operation};
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object;
use betterlite_router_ports::proxy_router::error::ProxyRouterError;
use uuid::Uuid;

use self::input::{Input, Resolver};
use self::{catalog::Catalog, sdk::Calls};
use crate::api::anthropic_messages_routes::errors::answer::missing_key_response;
use crate::api::response_tail::logging_view;
use crate::api::vector_file_routes::failure::{detail_response, internal_error};
use crate::api::vector_management_read::caller::CallerView;
use crate::auth::auth_identity::AuthContext;
use crate::passthrough_saas_routes::body::request_body_bytes;
use crate::pre_call_step::{PreCall, PreCallInput};
use crate::proxy_router::router::ProxyRouter;
use crate::state::ServerState;

mod azure;
mod catalog;
mod input;
mod reply;
mod sdk;
mod tests;
mod transport;

pub(crate) const LOOKUPS: [&str; 2] = [
    "/videos/characters/{character_id}",
    "/v1/videos/characters/{character_id}",
];
const VERSION: &str = env!("CARGO_PKG_VERSION");

pub(crate) struct Routes {
    pub(crate) server: Arc<ServerState>,
    pub(crate) pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
    pub(crate) standby: Option<Result<Arc<ProxyRouter>, ProxyRouterError>>,
    pub(crate) dispatch: Dispatch,
}

pub(crate) fn mount(state: Routes) -> Router {
    let mut router = Router::new()
        .route("/v1/videos/characters", post(handle))
        .route("/videos/characters", post(handle));
    for path in LOOKUPS {
        router = router.route(
            path,
            get(handle).fallback(|| async { detail_response(405, "Method Not Allowed") }),
        );
    }
    router.with_state(Arc::new(state))
}

fn caller(parts: &Parts) -> Result<UserAPIKeyAuth, Box<Response>> {
    if let Some(key) = parts.extensions.get::<UserAPIKeyAuth>() {
        return Ok(key.clone());
    }
    let Some(principal) = parts.extensions.get::<AuthContext>() else {
        return Err(Box::new(missing_key_response()));
    };
    match CallerView::from_principal(&principal.principal) {
        Ok(view) => Ok(view.key),
        Err(source) => Err(Box::new(source.into_response())),
    }
}

async fn handle(
    State(state): State<Arc<Routes>>,
    path: Option<Path<String>>,
    mut request: Request,
) -> Result<Response, ErrorResponse> {
    let bytes = request_body_bytes(&mut request).await.map_err(|err| *err)?;
    let (parts, _) = request.into_parts();
    let key = caller(&parts).map_err(|err| *err)?;
    let catalog = state.catalog().map_err(|err| *err)?;
    let input = match path {
        None => input::create(&parts, &bytes),
        Some(Path(id)) => input::get(
            &state.server.config.sections.request_body,
            &parts,
            &bytes,
            &id,
            catalog.as_deref().map(|view| -> &dyn Resolver { view }),
        ),
    }
    .map_err(|err| *err)?;
    let call = Call {
        state: &state,
        parts: &parts,
        key: &key,
        catalog,
    };
    Ok(Box::pin(call.process(input)).await)
}

struct Call<'request> {
    state: &'request Routes,
    parts: &'request Parts,
    key: &'request UserAPIKeyAuth,
    catalog: Option<Arc<Catalog>>,
}

impl Call<'_> {
    async fn process(&self, input: Input) -> Response {
        let admission = PreCallInput {
            data: input.data,
            request: self.parts,
            key: self.key,
            route_type: input.route_type,
            model: None,
            version: Some(VERSION),
            skip_guardrails: false,
        };
        let prepared = match self.state.pre_call.pre_call(admission).await {
            Ok(output) => output,
            Err(error) => return self.denied(error).await,
        };
        let Ok(log) = logging_view(&prepared) else {
            return internal_error();
        };
        let id = prepared.logging.litellm_call_id.clone();
        let data = prepared.data;
        let operation = self.operation(&data, input.video, prepared.logging);
        let context = CallContext::start(CallInputs {
            now: SystemTime::now,
            id: Uuid::new_v4,
            privacy: false,
            deadline: None,
        });
        let answer = self.state.dispatch.execute(operation, &context).await;
        match answer {
            Ok(
                CallResult::VideoCreateCharacter(VideoReply::Json(value))
                | CallResult::VideoGetCharacter(VideoReply::Json(value)),
            ) => self.success(value, input.encoding, log, data).await,
            Err(error) => self.rejected(error, data, &id).await,
            Ok(_other) => internal_error(),
        }
    }

    fn operation(&self, data: &Object, file: Option<VideoUpload>, log: LoggingState) -> Operation {
        let create = file.is_some();
        let team_id = team_id(self.key).map(str::to_owned);
        let calls = Arc::new(Calls {
            server: Arc::clone(&self.state.server),
            catalog: self.catalog.clone(),
            team_id: team_id.clone(),
            logging: Mutex::new(Some(log)),
        });
        let routing = self.catalog.as_ref().map(|catalog| Routing {
            view: Arc::<Catalog>::clone(catalog),
            calls: Arc::<Calls>::clone(&calls),
        });
        let entry = VideoCreateCharacterRequest {
            args: VideoCallArgs {
                fields: data.clone(),
                uploads: file.into_iter().collect(),
                specific_deployment: false,
            },
            team_id,
            admin: auth_is_proxy_admin(self.key),
            user_model: None,
            direct: calls,
            routing,
        };
        if create {
            Operation::VideoCreateCharacter(entry)
        } else {
            Operation::VideoGetCharacter(entry)
        }
    }
}
