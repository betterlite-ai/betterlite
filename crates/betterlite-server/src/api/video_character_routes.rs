use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use axum::extract::{Path, Request, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use axum::{Router, http::request::Parts};
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, readers::team_id};
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoReply, VideoUpload};
use betterlite_core::api::video_router_calls::user_config::VideoUserPorts;
use betterlite_core::dispatch::Dispatch;
use betterlite_core::operation::video_create_character::{Routing, VideoCreateCharacterRequest};
use betterlite_core::operation::{CallResult, Operation};
use betterlite_logging::logging_state::LoggingState as Log;
use betterlite_openai::openai_base_config::Object;
use futures_util::future::{BoxFuture, Shared};
use uuid::Uuid;

use self::input::{Input, Resolver};
use self::sdk::Calls;
use crate::api::anthropic_messages_routes::errors::answer::missing_key_response;
use crate::api::response_tail::logging_view;
use crate::api::vector_file_routes::failure::{detail_response, internal_error};
use crate::api::vector_management_read::caller::CallerView;
use crate::app::inference::video_runtime::{VideoRuntime, VideoRuntimeError, VideoSession};
use crate::app::pass_through::llm_pipeline::views::RouteViews;
use crate::auth::auth_identity::AuthContext;
use crate::passthrough_saas_routes::body::request_body_bytes;
use crate::pre_call::step_port::{PreCall, PreCallInput};
use crate::state::ServerState;

mod azure;
mod input;
mod reply;
pub(crate) mod sdk;
mod tests;
mod transport;

pub(crate) const LOOKUPS: [&str; 2] = [
    "/videos/characters/{character_id}",
    "/v1/videos/characters/{character_id}",
];
const VERSION: &str = env!("CARGO_PKG_VERSION");
type Setup = Shared<BoxFuture<'static, Option<Arc<Routes>>>>;

pub(crate) struct Routes {
    pub(crate) server: Arc<ServerState>,
    pub(crate) pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
    pub(crate) runtime: Result<Option<VideoRuntime>, VideoRuntimeError>,
    pub(crate) dispatch: Dispatch,
    // given even when the proxy has no router, since LiteLLM runs the user_config branch either way
    pub(crate) users: Arc<VideoUserPorts>,
}

impl Resolver for VideoRuntime {
    fn resolve(&self, id: &str) -> Option<String> {
        self.resolve(id)
            .inspect_err(|source| tracing::warn!(%source, "character model lookup failed"))
            .ok()
            .flatten()
    }
}

pub(crate) fn mount(state: Setup) -> Router {
    let mut router = Router::new()
        .route("/v1/videos/characters", post(handle))
        .route("/videos/characters", post(handle));
    for path in LOOKUPS {
        let lookup = get(handle).fallback(|| async { detail_response(405, "Method Not Allowed") });
        router = router.route(path, lookup);
    }
    router.with_state(state)
}

fn caller(parts: &Parts) -> Result<UserAPIKeyAuth, Box<Response>> {
    if let Some(key) = parts.extensions.get::<UserAPIKeyAuth>() {
        return Ok(key.clone());
    }
    let Some(principal) = parts.extensions.get::<AuthContext>() else {
        return Err(Box::new(missing_key_response()));
    };
    CallerView::from_principal(&principal.principal)
        .map(|view| view.key)
        .map_err(|source| Box::new(source.into_response()))
}

async fn handle(State(init): State<Setup>, id: Option<Path<String>>, mut req: Request) -> Response {
    let result = async {
        let bytes = request_body_bytes(&mut req).await?;
        let (parts, _) = req.into_parts();
        let key = caller(&parts)?;
        let state = init.await.ok_or_else(|| Box::new(internal_error()))?;
        let runtime = state.runtime.as_ref().map_err(|error| {
            tracing::error!(%error, "video character calls unavailable");
            Box::new(internal_error())
        })?;
        let input = match id {
            None => input::create(&parts, &bytes),
            Some(Path(raw)) => {
                let settings = &state.server.config.sections.request_body;
                let resolver = runtime.as_ref().map(|view| -> &dyn Resolver { view });
                input::get(settings, &parts, &bytes, &raw, resolver)
            }
        }?;
        let call = Call {
            state: &state,
            runtime: runtime.as_ref(),
            parts: &parts,
            key: &key,
        };
        let response: BoxFuture<'_, Response> = Box::pin(process(&call, input));
        Ok(response.await)
    };
    result.await.unwrap_or_else(|err: Box<Response>| *err)
}

struct Call<'request> {
    state: &'request Routes,
    runtime: Option<&'request VideoRuntime>,
    parts: &'request Parts,
    key: &'request UserAPIKeyAuth,
}

async fn process(call: &Call<'_>, input: Input) -> Response {
    let admission = PreCallInput {
        data: input.data,
        request: call.parts,
        key: call.key,
        route_type: input.route_type,
        version: Some(VERSION),
        model: None,
        skip_guardrails: false,
    };
    let prepared = match call.state.pre_call.pre_call(admission).await {
        Ok(output) => output,
        Err(error) => return call.denied(error).await,
    };
    let Ok(log) = logging_view(&prepared) else {
        return internal_error();
    };
    let id = prepared.logging.litellm_call_id.clone();
    let data = prepared.data;
    let task = operation(call, &data, input.video, prepared.logging);
    let context = CallContext::start(CallInputs {
        now: SystemTime::now,
        id: Uuid::new_v4,
        deadline: None,
        privacy: false,
    });
    let answer = call.state.dispatch.execute(task, &context).await;
    match answer {
        Ok(
            CallResult::VideoCreateCharacter(VideoReply::Json(value))
            | CallResult::VideoGetCharacter(VideoReply::Json(value)),
        ) => call.success(value, input.encoding, log, data).await,
        Err(error) => call.rejected(error, data, &id).await,
        Ok(_other) => internal_error(),
    }
}

fn operation(call: &Call<'_>, data: &Object, file: Option<VideoUpload>, log: Log) -> Operation {
    let create = file.is_some();
    let team_id = team_id(call.key).map(str::to_owned);
    let adapter = Arc::new(Calls {
        server: Arc::clone(&call.state.server),
        logging: Mutex::new(Some(Box::new(log))),
    });
    let routing = call.runtime.map(|runtime| {
        let sdk = VideoSession::Characters(Arc::<Calls>::clone(&adapter));
        Routing {
            view: Arc::<RouteViews>::clone(&runtime.view),
            calls: runtime.bind(sdk, data, call.key),
        }
    });
    let entry = VideoCreateCharacterRequest {
        args: VideoCallArgs {
            fields: data.clone(),
            uploads: file.into_iter().collect(),
            specific_deployment: false,
        },
        team_id,
        admin: auth_is_proxy_admin(call.key),
        user_model: None,
        direct: adapter,
        routing,
        users: Arc::clone(&call.state.users),
    };
    if create {
        Operation::VideoCreateCharacter(entry)
    } else {
        Operation::VideoGetCharacter(entry)
    }
}
