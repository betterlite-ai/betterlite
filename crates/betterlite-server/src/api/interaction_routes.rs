use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Request, State};
use axum::http::{Method, request::Parts};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::tls::TlsPolicy;
use betterlite_core::api::request_body::RequestBodyError;
use betterlite_interactions::poll_settings::{PollSettings, PollSettingsError};
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_models::resolution::CatalogTables;
use betterlite_openai::openai_base_config::Object;
use betterlite_vertex::studio_interactions::config::GoogleInteractionsShared;

use self::polls::Polls;
use self::processing::{InteractionCall, InteractionProcessing};
use crate::api::agents::collection_routes::merge::{PROVIDER_FIELD, default_provider};
use crate::api::anthropic_messages_routes::errors::answer::missing_key_response;
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::vector_management_read::caller::CallerView;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::auth::auth_context_sources::rewrite::Markers;
use crate::auth::auth_identity::AuthContext;
use crate::mcp::oauth_routes::body_failure;
use crate::passthrough_saas_routes::body::{JsonBodyError, request_json_body};
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::server::chat_setup::vertex_embedding::vertex_credential_cache;
use crate::state::{ServerState, logging_wiring};

pub(crate) mod calls;
pub(crate) mod create;
pub(crate) mod polls;
pub mod processing;
pub(crate) mod reply;
mod tests;

const VERSION: &str = env!("CARGO_PKG_VERSION");

pub(crate) struct Resources {
    pub(crate) server: Arc<ServerState>,
    pub(crate) google: Arc<GoogleInteractionsShared>,
    pub(crate) callbacks: Arc<OwnedSuccessHandler>,
    pub(crate) tls: TlsPolicy,
    pub(crate) polling: Result<PollSettings, PollSettingsError>,
    pub(crate) polls: Polls,
}

pub(crate) fn resources(server: &Arc<ServerState>) -> Result<Resources, RouterCallsError> {
    let sections = &server.config.sections;
    let shared = &server.shared;
    let wiring = logging_wiring::Slot::wiring(server)
        .map_err(|error| RouterCallsError::Logging(Box::new(error)))?;
    let resources = Resources {
        server: Arc::clone(server),
        google: Arc::new(GoogleInteractionsShared {
            studio: sections.studio_identity.clone(),
            vertex: sections.vertex_credential_sources.clone(),
            mint: Arc::new(vertex_credential_cache(server)),
            tables: CatalogTables::new(Arc::clone(&shared.model_cost)),
            model_alias_map: sections
                .bedrock_services_batch_records
                .model_alias_map
                .clone(),
        }),
        callbacks: Arc::clone(&wiring.success),
        tls: TlsPolicy::resolve(&server.config, &shared.environment, None)
            .map_err(RouterCallsError::Agents)?,
        polling: PollSettings::from_env_map(&shared.environment),
        polls: Polls::default(),
    };
    Ok(resources)
}

struct Routes {
    server: Arc<ServerState>,
    step: Arc<dyn PreCall<UserAPIKeyAuth>>,
    processing: Arc<dyn InteractionProcessing>,
}

pub fn routes(
    server: &Arc<ServerState>,
    step: Arc<dyn PreCall<UserAPIKeyAuth>>,
    processing: Arc<dyn InteractionProcessing>,
) -> Router {
    let state = Routes {
        server: Arc::clone(server),
        step,
        processing,
    };
    let mut router = Router::new();
    for base in ["/interactions", "/v1beta/interactions"] {
        let item = format!("{base}/{{interaction_id}}");
        router = router
            .route(base, post(handle))
            .route(&item, get(handle).delete(handle))
            .route(&format!("{item}/cancel"), post(handle));
    }
    router.with_state(Arc::new(state))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Create,
    Get,
    Delete,
    Cancel,
}

impl Operation {
    #[must_use]
    pub const fn route(self) -> RouteType {
        match self {
            Self::Create => RouteType::CreateInteraction,
            Self::Get => RouteType::GetInteraction,
            Self::Delete => RouteType::DeleteInteraction,
            Self::Cancel => RouteType::CancelInteraction,
        }
    }
}

async fn handle(
    State(state): State<Arc<Routes>>,
    path: Option<Path<String>>,
    mut request: Request,
) -> Response {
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
    Box::pin(process(&state, operation, &key, &parts, data)).await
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
            return Err(Box::new(reply::reserved(field)));
        }
    }
    if fields
        .get("extra_headers")
        .and_then(JsonValue::as_object)
        .is_some_and(|headers| headers.keys().any(|name| name.eq_ignore_ascii_case("host")))
    {
        return Err(Box::new(reply::reserved("extra_headers.Host")));
    }
    if fields.get(PROVIDER_FIELD).is_some_and(JsonValue::is_null) {
        fields.remove(PROVIDER_FIELD);
    }
    Ok(fields.into_iter().collect())
}

async fn process(
    state: &Routes,
    operation: Operation,
    key: &UserAPIKeyAuth,
    parts: &Parts,
    body: Object,
) -> Response {
    let model = body
        .get("model")
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let input = PreCallInput {
        data: body,
        request: parts,
        key,
        route_type: operation.route(),
        version: Some(VERSION),
        model: model.as_deref(),
        skip_guardrails: false,
    };
    let PreCallOutput { data, logging } = match state.step.pre_call(input).await {
        Ok(output) => output,
        Err(error) => {
            let failure = LlmApiFailure::from(error.failure);
            return state
                .processing
                .handle_exception(failure, &error.data, key)
                .await;
        }
    };
    let markers = parts.extensions.get::<Markers>();
    let original = markers.and_then(|marker| marker.client_model.as_deref());
    let call = InteractionCall {
        data: &data,
        logging,
        request: parts,
        key,
        operation,
        client_model: original.or(model.as_deref()),
        version: VERSION,
    };
    match state.processing.process(call).await {
        Ok(response) => response,
        Err(failure) => state.processing.handle_exception(failure, &data, key).await,
    }
}
