use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Request, State};
use axum::http::{Method, request::Parts};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::tls::{TlsPolicy, TlsPolicyError};
use betterlite_core::api::interactions::streaming::call_logging::StreamHandles;
use betterlite_core::api::request_body::RequestBodyError;
use betterlite_interactions::poll_settings::{PollSettings, PollSettingsError};
use betterlite_logging::logging_interactions::reservation::ReservationRelease;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_models::resolution::CatalogTables;
use betterlite_openai::openai_base_config::Object;
use betterlite_vertex::studio_interactions::config::GoogleInteractionsShared;
use thiserror::Error;
use tokio_util::task::TaskTracker;

use crate::api::agents::collection_routes::merge::{PROVIDER_FIELD, default_provider};
use crate::api::anthropic_messages_routes::errors::answer::missing_key_response;
use crate::api::response_tail::logging_view;
use crate::api::vector_file_routes::failure::internal_error;
use crate::api::vector_management_read::caller::CallerView;
use crate::auth::auth_identity::AuthContext;
use crate::custom_headers::input::KeyHeaderView;
use crate::mcp::oauth_routes::body_failure;
use crate::passthrough_saas_routes::body::{JsonBodyError, request_json_body};
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::{PreCall, PreCallInput};
use crate::server::ServerError;
use crate::server::chat_setup::vertex_embedding::vertex_credential_cache;
use crate::state::{ServerState, logging_wiring};

use self::polls::Polls;
use self::reply::Reply;

mod calls;
mod create;
mod polls;
mod reply;
mod tests;

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Error)]
pub enum SetupError {
    #[error("could not start interaction callbacks")]
    Logging(#[source] Box<ServerError>),
    #[error(transparent)]
    Tls(#[from] TlsPolicyError),
    #[error(transparent)]
    Poll(#[from] PollSettingsError),
}

struct Routes<Release> {
    server: Arc<ServerState>,
    step: Arc<dyn PreCall<UserAPIKeyAuth>>,
    google: Arc<GoogleInteractionsShared>,
    callbacks: Arc<OwnedSuccessHandler>,
    tasks: TaskTracker,
    tls: TlsPolicy,
    polling: PollSettings,
    polls: Polls<Release>,
    release: Release,
}

pub fn routes<Release>(
    server: &Arc<ServerState>,
    step: Arc<dyn PreCall<UserAPIKeyAuth>>,
    tasks: TaskTracker,
    release: Release,
) -> Result<Router, SetupError>
where
    Release: ReservationRelease + Clone + 'static,
{
    let sections = &server.config.sections;
    let shared = &server.shared;
    let wiring = logging_wiring::Slot::wiring(server)
        .map_err(|error| SetupError::Logging(Box::new(error)))?;
    let state = Routes {
        server: Arc::clone(server),
        step,
        google: Arc::new(GoogleInteractionsShared {
            studio: sections.studio_identity.clone(),
            vertex: sections.vertex_credential_sources.clone(),
            mint: Arc::new(vertex_credential_cache(server)),
            tables: CatalogTables::new(Arc::clone(&shared.bundled_catalog)),
            model_alias_map: sections
                .bedrock_services_batch_records
                .model_alias_map
                .clone(),
        }),
        callbacks: Arc::clone(&wiring.success),
        tasks,
        tls: TlsPolicy::resolve(&server.config, &shared.environment, None)?,
        polling: PollSettings::from_env_map(&shared.environment)?,
        polls: Polls::default(),
        release,
    };
    let handler = handle::<Release>;
    let mut router = Router::new();
    for base in ["/interactions", "/v1beta/interactions"] {
        let item = format!("{base}/{{interaction_id}}");
        router = router
            .route(base, post(handler))
            .route(&item, get(handler).delete(handler))
            .route(&format!("{item}/cancel"), post(handler));
    }
    Ok(router.with_state(Arc::new(state)))
}

#[derive(Clone, Copy)]
enum Operation {
    Create,
    Get,
    Delete,
    Cancel,
}

impl Operation {
    const fn route(self) -> RouteType {
        match self {
            Self::Create => RouteType::CreateInteraction,
            Self::Get => RouteType::GetInteraction,
            Self::Delete => RouteType::DeleteInteraction,
            Self::Cancel => RouteType::CancelInteraction,
        }
    }
}

async fn handle<Release>(
    State(state): State<Arc<Routes<Release>>>,
    path: Option<Path<String>>,
    mut request: Request,
) -> Response
where
    Release: ReservationRelease + Clone + 'static,
{
    let key = if let Some(key) = request.extensions().get::<UserAPIKeyAuth>() {
        key.clone()
    } else if let Some(context) = request.extensions().get::<AuthContext>() {
        match CallerView::from_principal(&context.principal) {
            Ok(view) => view.key,
            Err(error) => return error.into_response(),
        }
    } else {
        return missing_key_response();
    };
    let (operation, mut data) = if let Some(Path(id)) = path {
        let operation = match *request.method() {
            Method::DELETE => Operation::Delete,
            Method::POST => Operation::Cancel,
            _ => Operation::Get,
        };
        let mut fields = Object::new();
        fields.insert("interaction_id".to_owned(), JsonValue::String(id));
        (operation, fields)
    } else {
        request.extensions_mut().insert(Arc::clone(&state.server));
        match create_data(&mut request).await {
            Ok(fields) => (Operation::Create, fields),
            Err(error) => return *error,
        }
    };
    default_provider(&mut data);
    let (parts, _) = request.into_parts();
    Box::pin(state.process(operation, &key, &parts, data)).await
}

async fn create_data(request: &mut Request) -> Result<Object, Box<Response>> {
    let mut fields = match request_json_body(request).await {
        Ok(fields) => fields,
        Err(JsonBodyError::NotAnObject) => {
            return Err(Box::new(body_failure(&RequestBodyError::NotAnObject)));
        }
        Err(JsonBodyError::Response(error)) => return Err(error),
    };
    // Only configuration may redirect the proxy's credentials or weaken the transport.
    for field in [
        "api_base",
        "ssl_verify",
        "vertex_credentials",
        "vertex_ai_credentials",
    ] {
        if fields.get(field).is_some_and(|value| !value.is_null()) {
            return Err(reply::reserved(field));
        }
    }
    if fields
        .get("extra_headers")
        .and_then(JsonValue::as_object)
        .is_some_and(|headers| headers.keys().any(|name| name.eq_ignore_ascii_case("host")))
    {
        return Err(reply::reserved("extra_headers.Host"));
    }
    if fields.get(PROVIDER_FIELD).is_some_and(JsonValue::is_null) {
        fields.remove(PROVIDER_FIELD);
    }
    Ok(fields.into_iter().collect())
}

impl<Release: ReservationRelease + Clone + 'static> Routes<Release> {
    async fn process(
        &self,
        operation: Operation,
        key: &UserAPIKeyAuth,
        parts: &Parts,
        data: Object,
    ) -> Response {
        let model = data
            .get("model")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        let input = PreCallInput {
            data,
            request: parts,
            key,
            route_type: operation.route(),
            version: Some(VERSION),
            model: model.as_deref(),
            skip_guardrails: false,
        };
        let Ok(view) = KeyHeaderView::from_key(key) else {
            return internal_error();
        };
        let prepared = match self.step.pre_call(input).await {
            Ok(output) => output,
            Err(error) => return reply::denied(&self.server, view, parts, error),
        };
        let Ok((log, data_view)) = logging_view(&prepared) else {
            return internal_error();
        };
        let reply = Reply {
            server: &self.server,
            parts,
            key: view,
            id: prepared.logging.litellm_call_id.clone(),
            data: data_view,
            log: Some(log),
        };
        let handles = StreamHandles {
            state: Arc::default(),
            callbacks: Arc::clone(&self.callbacks),
            tasks: self.tasks.clone(),
        };
        match Box::pin(self.dispatch(operation, prepared, handles)).await {
            Ok(answer) => reply.success(answer),
            Err(error) => reply.exception(error.raised()),
        }
    }
}
