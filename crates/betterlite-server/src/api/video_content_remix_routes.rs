use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{FromRequestParts, Path, Request};
use axum::http::{HeaderMap, Method, header::ALLOW, request::Parts};
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_body::{JsonObject, RequestBodyInput};
use betterlite_core::operation::video_content::VideoContentRequest;
use betterlite_core::operation::video_generation::Job;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::openai_video_identifiers::ids::decode_video_id_with_provider;
use betterlite_router::model_catalog_lookup::error::LookupError;
use tokio::sync::OnceCell;

use super::provider_hints::{provider_from_body, provider_from_headers, provider_from_query};
use super::vector_file_routes::failure::{detail_response, internal_error};
use super::video_routes::{V1_VIDEO, V1_VIDEOS, VIDEO, VIDEOS};
use crate::auth::auth_headers::lowercased_headers;
use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::auth::failures::{
    StageFailure, body_too_large_response, stage_failure_response, unreadable_body_response,
};
use crate::error_body::{AuthenticationFailure, unauthenticated};
use crate::mcp::oauth_routes::body_failure;
use crate::pre_call::step_port::{PreCall, PreCallOutput};
use crate::request_body::read_request_body;
use crate::state::ServerState;
use crate::virtual_key_auth::authenticate;

const CONTENT: &str = "/videos/{video_id}/content";
const V1_CONTENT: &str = "/v1/videos/{video_id}/content";
const REMIX: &str = "/videos/{video_id}/remix";
const V1_REMIX: &str = "/v1/videos/{video_id}/remix";
pub(crate) const WRONG_METHOD: &str = "Method Not Allowed";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Endpoint {
    Content,
    Remix,
    Call(Job),
}

pub(crate) type Build = dyn Fn(&Arc<ServerState>) -> Routes + Send + Sync;
pub(crate) type Resolver = dyn Fn(&str) -> Result<Option<String>, LookupError> + Send + Sync;
pub(crate) type Bind = dyn Fn(PreCallOutput, &UserAPIKeyAuth) -> Result<VideoContentRequest, Box<Response>>
    + Send
    + Sync;

pub(crate) struct Routes {
    pub(crate) server: Arc<ServerState>,
    pub(crate) step: Arc<dyn PreCall<UserAPIKeyAuth>>,
    pub(crate) resolve: Arc<Resolver>,
    pub(crate) bind: Arc<Bind>,
}

pub(crate) fn mount(routes: Arc<Startup>) -> Router {
    // Keep the gateway's default 405 fallback from advertising axum's implicit HEAD.
    let content =
        get(handle).fallback(|| async { ([(ALLOW, "GET")], detail_response(405, WRONG_METHOD)) });
    let remix =
        post(handle).fallback(|| async { ([(ALLOW, "POST")], detail_response(405, WRONG_METHOD)) });
    Router::new()
        .route(CONTENT, content.clone())
        .route(V1_CONTENT, content)
        .route(REMIX, remix.clone())
        .route(V1_REMIX, remix)
        .with_state(routes)
}

pub(crate) fn endpoint(pattern: &str) -> Option<Endpoint> {
    match pattern {
        CONTENT | V1_CONTENT => Some(Endpoint::Content),
        REMIX | V1_REMIX => Some(Endpoint::Remix),
        VIDEOS | V1_VIDEOS => Some(Endpoint::Call(Job::Generation)),
        VIDEO | V1_VIDEO => Some(Endpoint::Call(Job::Status)),
        _ => None,
    }
}

pub(crate) fn hint(headers: &HeaderMap, query: Option<&str>) -> Option<String> {
    provider_from_headers(headers)
        .filter(|name| !name.is_empty())
        .or_else(|| provider_from_query(query).filter(|name| !name.is_empty()))
}

// the body getter's value, used only when it is a non-empty string
pub(crate) fn body_hint(fields: &JsonObject) -> Option<String> {
    provider_from_body(fields)
        .and_then(JsonValue::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

// Authentication parses the body before the endpoint considers any provider hint.
pub(crate) async fn admit(route: Endpoint, request: Request, next: Next) -> Response {
    let method = request.method();
    let (allow, accepted) = match route {
        Endpoint::Content | Endpoint::Call(Job::Status) => (Method::GET, method == Method::GET),
        Endpoint::Remix => (Method::POST, method == Method::POST),
        // FastAPI registered POST /videos before GET /videos, so its 405 names POST
        Endpoint::Call(Job::Generation | Job::List) => (
            Method::POST,
            method == Method::POST || method == Method::GET,
        ),
    };
    if !accepted {
        return (
            [(ALLOW, allow.as_str())],
            detail_response(405, WRONG_METHOD),
        )
            .into_response();
    }
    let Some(server) = request.extensions().get::<Arc<ServerState>>().cloned() else {
        return next.run(request).await;
    };
    let master = server.config.general_settings.master_key.clone();
    Box::pin(authenticate(server, master, request, next, auth_failure)).await
}

fn auth_failure(failure: &StageFailure) -> Response {
    if matches!(failure, StageFailure::Authentication(reason)
        if matches!(**reason, AuthenticationFailure::Missing))
    {
        return unauthenticated();
    }
    stage_failure_response(failure)
}

async fn handle(
    VideoServices(routes): VideoServices,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let route = if request.method() == Method::POST {
        Endpoint::Remix
    } else {
        Endpoint::Content
    };
    let (parts, data) =
        match prepare(route, &id, request, &routes.server, routes.resolve.as_ref()).await {
            Ok(input) => input,
            Err(response) => return *response,
        };
    let Some(key) = parts.extensions.get::<UserAPIKeyAuth>() else {
        return unauthenticated();
    };
    let call = (route, id.as_str(), Vec::new());
    Box::pin(processing::run(&routes, &parts, key, data, call)).await
}

pub(crate) async fn prepare(
    route: Endpoint,
    id: &str,
    request: Request,
    server: &ServerState,
    resolve: &Resolver,
) -> Result<(Parts, Object), Box<Response>> {
    let limit = max_body_bytes(&request);
    let (parts, body) = request.into_parts();
    let preferred = hint(&parts.headers, parts.uri.query());
    let mut fields = if route == Endpoint::Remix || preferred.is_none() {
        decode(server, &parts, &buffer(body, limit).await?)?
    } else {
        JsonObject::new()
    };
    let decoded = decode_video_id_with_provider(id);
    let provider = preferred
        .or_else(|| body_hint(&fields))
        .or_else(|| decoded.custom_llm_provider.filter(|name| !name.is_empty()))
        .or_else(|| (route == Endpoint::Call(Job::Status)).then(|| "openai".to_owned()));
    if route != Endpoint::Remix {
        fields.clear();
    }
    fields.insert("video_id".to_owned(), JsonValue::from(id));
    if let Some(name) = provider {
        fields.insert("custom_llm_provider".to_owned(), JsonValue::String(name));
    }
    if let Some(model) = decoded.model_id.filter(|value| !value.is_empty())
        && let Some(name) = resolve(&model)
            .map_err(|error| {
                tracing::error!(%error,"video model lookup failed");
                Box::new(internal_error())
            })?
            .filter(|value| !value.is_empty())
    {
        fields.insert("model".to_owned(), JsonValue::String(name));
    }
    Ok((parts, fields.into_iter().collect()))
}

pub(crate) async fn buffer(body: Body, limit: usize) -> Result<Bytes, Box<Response>> {
    read_body(body, limit).await.map_err(|error| {
        Box::new(match error {
            BufferError::TooLarge { observed } => body_too_large_response(observed, limit),
            BufferError::Unreadable(_) => unreadable_body_response(),
        })
    })
}

// B1100's reader: a multipart body keeps its text fields and drops every file part
pub(crate) fn decode(
    server: &ServerState,
    parts: &Parts,
    bytes: &[u8],
) -> Result<JsonObject, Box<Response>> {
    let input = RequestBodyInput {
        method: parts.method.to_string(),
        route_path: parts.uri.path().to_owned(),
        headers: lowercased_headers(&parts.headers),
        query_params: BTreeMap::new(),
        body: bytes.to_vec(),
        client_requested_model: None,
        cached_body: None,
        form_fields: None,
    };
    read_request_body(
        &input,
        &server.config.sections.request_body,
        &ApiLimits::default(),
    )
    .map(|result| result.body)
    .map_err(|error| Box::new(body_failure(&error)))
}

pub(crate) struct Startup {
    pub(crate) server: Arc<ServerState>,
    pub(crate) build: Box<Build>,
    pub(crate) ready: OnceCell<Arc<Routes>>,
}

pub(crate) struct VideoServices(pub(crate) Arc<Routes>);

impl FromRequestParts<Arc<Startup>> for VideoServices {
    type Rejection = Response;

    async fn from_request_parts(
        _parts: &mut Parts,
        state: &Arc<Startup>,
    ) -> Result<Self, Self::Rejection> {
        // The pre-call step parses the bundled catalog. Only a video request needs it.
        let tracker = &state.server.shared.http.tracker;
        state
            .ready
            .get_or_try_init(|| {
                let startup = Arc::clone(state);
                tracker.spawn_blocking(move || Arc::new((startup.build)(&startup.server)))
            })
            .await
            .map(|routes| Self(Arc::clone(routes)))
            .map_err(|error| {
                tracing::error!(%error, "video services could not start");
                internal_error()
            })
    }
}

pub(crate) mod processing;
pub(crate) mod tests;
