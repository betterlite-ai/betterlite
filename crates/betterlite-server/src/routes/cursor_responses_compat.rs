use axum::extract::{Request, State};
use axum::http::Uri;
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Extension, Router};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::cursor_responses_compat::Dialect;
use betterlite_core::api::response_chat_dispatch::input::StreamStamps;
use std::sync::Arc;
use std::time::SystemTime;
use tokio::sync::{Notify, OnceCell};
use tower::ServiceExt as _;

use crate::api::cursor_responses_compat::{CHAT_PATH, keepalive, prepare, responses, stream};
use crate::api::responses_read_routes::error::internal;
use crate::api::responses_read_routes::state::ResponsesReadState;
use crate::api::responses_routes::handler::{CreateState, create};
use crate::app::inference::failure_logging::FailureSlot;
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::response_cache::CacheStepSlot;
use crate::app::inference::stream_generator::stream_generator;
use crate::auth::auth_identity::AuthContext;
use crate::model_list::model_routes;
use crate::pre_call::step_port::PreCall;
use crate::routes::chat::{chat_routes_with_call_id, streaming::ChatCalls};
use crate::server::ServerError;
use crate::state::ServerState;

struct Services {
    dispatch: keepalive::Dispatch,
    server: Arc<ServerState>,
    models: Router,
    chat: Result<(Router, Arc<ChatCalls>), ServerError>,
    pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
    stamps: StreamStamps,
    now: fn() -> SystemTime,
    // one cache step for every agent create, so the response cache is opened once per mount
    cache: CacheStepSlot,
    // one failure exit for every agent create, since the runtime compiles its redaction patterns
    failures: FailureSlot,
}

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let include = state
        .config
        .sections
        .error_body_call_id
        .include_call_id_in_error_body;
    let chat = ChatCalls::new(&state.config, Arc::clone(&state.executor), state)
        .map_err(ServerError::from)
        .and_then(|calls| {
            let port = Arc::new(calls);
            let router = chat_routes_with_call_id(Arc::clone(&port), include)?;
            Ok((router, port))
        });
    let services = Services {
        dispatch: keepalive::Dispatch::new(state),
        server: Arc::clone(state),
        models: model_routes(&state.config.model_list),
        chat,
        pre_call: pre_call_step(state),
        stamps: StreamStamps::default(),
        now: SystemTime::now,
        cache: Arc::new(OnceCell::new()),
        failures: Arc::new(OnceCell::new()),
    };
    Router::new()
        .route("/cursor/models", get(models))
        .route("/cursor/v1/models", get(models))
        .route(CHAT_PATH, post(completions))
        .with_state(Arc::new(services))
}

async fn models(State(services): State<Arc<Services>>, mut request: Request) -> Response {
    // The in-process model_list call receives neither query parameters nor a request for format negotiation.
    *request.uri_mut() = Uri::from_static("/models");
    request.headers_mut().remove("anthropic-version");
    let Ok(answer) = services.models.clone().oneshot(request).await;
    answer
}

async fn completions(State(services): State<Arc<Services>>, request: Request) -> Response {
    let (dialect, mut normalized) = match Box::pin(prepare(request)).await {
        Ok(result) => result,
        Err(response) => return *response,
    };
    let (chat, calls) = match &services.chat {
        Ok(pair) => pair,
        Err(failure) => return internal(&failure.to_string()),
    };
    match dialect {
        Dialect::Chat => {
            *normalized.uri_mut() = Uri::from_static("/chat/completions");
            let Ok(answer) = chat.clone().oneshot(normalized).await;
            answer
        }
        Dialect::Responses => Box::pin(agent(&services, normalized, calls)).await,
    }
}

async fn agent(services: &Services, request: Request, calls: &Arc<ChatCalls>) -> Response {
    let server = &services.server;
    let read = ResponsesReadState::from_server(server);
    let limits = read.limits;
    let capture = Arc::new(responses::Capture {
        step: Arc::clone(&services.pre_call),
        call: OnceCell::new(),
        admitted: Notify::new(),
    });
    let generator = stream::CursorGenerator {
        server: Arc::clone(server),
        stamps: services.stamps,
        limits,
        factory: |state, cleanup| Box::pin(stream_generator(state, cleanup, None)),
        capture: Arc::clone(&capture),
        now: services.now,
    };
    let state = Arc::new(CreateState {
        server: Arc::clone(&services.dispatch.server),
        read,
        pre_call: Arc::<responses::Capture>::clone(&capture),
        chat: Ok(Arc::clone(calls)),
        generator: Arc::new(generator),
        guardrail: None,
        failure: None,
        cache: Arc::clone(&services.cache),
        failures: Arc::clone(&services.failures),
    });
    let caller = request
        .extensions()
        .get::<AuthContext>()
        .cloned()
        .map(Extension);
    let execution = Box::pin(create(State(state), caller, request));
    services
        .dispatch
        .respond(execution, &capture, services.stamps, limits)
        .await
}
