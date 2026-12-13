mod indexes;
mod processing;
pub(crate) mod registry;
mod sdk;
mod tests;

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{Method, StatusCode, request::Parts};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use axum::{Json, Router};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_core::api::vector_store_http_write::error::ClientError;
use betterlite_core::api::vector_store_http_write::service::ClientSource;
use betterlite_openai::openai_base_config::Object;
use serde::Serialize;
use thiserror::Error;
use tokio::sync::OnceCell;

use self::registry::{RegistryError, Stores};
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::fine_tuning_reply::unauthenticated;
use crate::api::request_payload::{RequestJson, request_json};
use crate::api::responses_routes::processing::Admission;
use crate::api::vector_file_routes::failure::{detail_response, internal_error};
use crate::api::vector_file_routes::processing::ProcessorSettings;
use crate::api::vector_management_read::caller::CallerView;
use crate::api::vector_store_routes::{Call, Operation, search_method_error, validate_destination};
use crate::app::spend::cli_writer_store;
use crate::auth::auth_identity::AuthContext;
use crate::auth::route_match::decoded_route_path;
use crate::error_body::json_error;
use crate::error_handlers::request::ErrorRequest;
use crate::pre_call::rewrites::CliOverrides;
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::{PreCallSettings, PreCallStep};
use crate::state::ServerState;

pub(crate) const INDEX_PATH: &str = "/v1/indexes";
const NO_HOOK: &str = "Managed vector stores not configured. Please ensure the proxy is initialized with database support.";

pub(super) struct Routes {
    pub(super) server: Arc<ServerState>,
    stores: Result<Stores, RegistryError>,
    pub(super) step: Admission,
    pub(super) version: Option<String>,
}

impl ClientSource for sdk::Pending<'_> {
    type Client = Self;

    fn client(&self, ssl_verify: Option<bool>) -> Result<Self, ClientError> {
        Ok(Self {
            verify: ssl_verify,
            ..*self
        })
    }
}

impl Routes {
    pub(super) fn error_request<'request>(
        &'request self,
        parts: &'request Parts,
    ) -> ErrorRequest<'request> {
        let settings = &self.server.config.sections.error_body_call_id;
        ErrorRequest {
            method: &parts.method,
            path: parts.uri.path(),
            headers: &parts.headers,
            span: None,
            span_logger: None,
            otel_v2: false,
            notices: self.server.proxy_diagnostics.notices.as_ref(),
            include_call_id_in_error_body: settings.include_call_id_in_error_body,
        }
    }

    fn new(server: Arc<ServerState>, options: ProcessorSettings) -> Self {
        let settings = &server.config.sections.moderation_model;
        let defaults = ModelDefaults {
            completion_model: settings.completion_model.clone(),
            image_generation_model: settings.image_generation_model.clone(),
            moderation_model: settings.moderation_model.clone(),
        };
        let step = PreCallStep::<MessagesKey>::standalone(PreCallSettings {
            fallback_errors: server.config.sections.fallback_errors.clone(),
            pre_call: server.config.sections.pre_call.clone(),
            overrides: CliOverrides {
                temperature: options.user_temperature,
                request_timeout: options.user_request_timeout,
                max_tokens: options.user_max_tokens,
                api_base: options.user_api_base,
            },
            user_model: options.user_model,
            model_defaults: defaults,
        });
        Self {
            stores: Stores::new(&server, cli_writer_store(&server)),
            server,
            step: Admission(Arc::new(step)),
            version: options.version,
        }
    }
}

pub(super) fn timeout_response() -> Response {
    json_error(
        StatusCode::REQUEST_TIMEOUT,
        "request timed out",
        "invalid_request_error",
        "408",
    )
}

pub(crate) fn routes(server: &Arc<ServerState>, options: ProcessorSettings) -> Router {
    let state = Routes::new(Arc::clone(server), options);
    let collection = get(handle).post(handle);
    let item = collection.clone().delete(handle);
    Router::new()
        .route("/v1/vector_stores", collection.clone())
        .route("/vector_stores", collection.clone())
        .route("/v1/vector_stores/{*tail}", item.clone())
        .route("/vector_stores/{*tail}", item)
        .route(INDEX_PATH, collection)
        .with_state(Arc::new(state))
}

pub(crate) fn search_id(path: &str) -> Option<&str> {
    path.strip_prefix("/v1/vector_stores/")
        .or_else(|| path.strip_prefix("/vector_stores/"))?
        .strip_suffix("/search")
}

async fn handle(State(state): State<Arc<Routes>>, parts: Parts, body: Bytes) -> Response {
    let Some(path) = decoded_route_path(parts.uri.path()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Some(response) = search_method_error(&path, &parts.method) {
        return response;
    }
    let auth = if let Some(token) = parts.extensions.get::<UserAPIKeyAuth>() {
        token.clone()
    } else if let Some(identity) = parts.extensions.get::<AuthContext>() {
        match CallerView::from_principal(&identity.principal) {
            Ok(view) => view.key,
            Err(error) => return error.into_response(),
        }
    } else {
        return unauthenticated();
    };
    let Ok(stores) = &state.stores else {
        return internal_error();
    };
    if path == INDEX_PATH {
        let payload = (parts.method == Method::POST).then_some(body.as_ref());
        return indexes::handle(&state, stores, &parts, &auth, payload).await;
    }
    if let Some(operation) = Operation::resolve(&path, parts.method.as_str()) {
        let call = Call {
            state: &state,
            stores,
            key: &auth,
            request: &parts,
        };
        return Box::pin(serve_store(call, operation, &body)).await;
    }
    Box::pin(dispatch(&state, stores, &auth, &parts, (&path, &body))).await
}

async fn serve_store(call: Call<'_>, operation: Operation<'_>, body: &[u8]) -> Response {
    let failure = OnceCell::new();
    let source = sdk::Pending {
        server: &call.state.server,
        pool: &call.stores.clients,
        failure: &failure,
        studio_create: None,
        verify: None,
    };
    let response = call.run(operation, body, source).await;
    match failure.into_inner() {
        None => response,
        Some(sdk::InvokeError::Deadline(_)) => timeout_response(),
        Some(error) => {
            tracing::error!(%error, "vector store transport unavailable");
            internal_error()
        }
    }
}

async fn dispatch(
    state: &Routes,
    stores: &Stores,
    auth: &UserAPIKeyAuth,
    parts: &Parts,
    (path, body): (&str, &[u8]),
) -> Response {
    if parts.method != Method::POST {
        return detail_response(404, "Not Found");
    }
    let settings = &state.server.config.sections.request_body;
    let mut data = match request_json(parts, body, settings, &ApiLimits::default()) {
        Ok(RequestJson::Object(data)) => data,
        Ok(RequestJson::NonObject(kind)) => {
            return detail_response(400, &format!("Expected an object, got {kind}"));
        }
        Err(response) => return *response,
    };
    let route = match prepare(&mut data, stores, auth, path).await {
        Ok(value) => value,
        Err(response) => return *response,
    };
    processing::run(state, stores, auth, parts, (route, data)).await
}

async fn prepare(
    data: &mut Object,
    stores: &Stores,
    auth: &UserAPIKeyAuth,
    path: &str,
) -> Result<RouteType, Box<Response>> {
    let search = search_id(path);
    if search.is_some()
        && let Some(response) = selection_error(data, "the search request body")
    {
        return Err(Box::new(response));
    }
    validate_destination(data)?;
    if let Some(id) = search {
        data.insert(
            "vector_store_id".to_owned(),
            JsonValue::String(id.to_owned()),
        );
        stores.overlay(data, id, Some(auth)).await?;
        return Ok(RouteType::VectorStoreSearch);
    }
    if !matches!(path, "/v1/vector_stores" | "/vector_stores") {
        return Err(Box::new(detail_response(404, "Not Found")));
    }
    let names = target_models(data.remove("target_model_names"))
        .map_err(|error| Box::new(detail_response(400, &error.to_string())))?;
    if !names.is_empty() {
        return Err(Box::new(detail_response(500, NO_HOOK)));
    }
    Ok(RouteType::VectorStoreCreate)
}

fn target_models(value: Option<JsonValue>) -> Result<Vec<JsonValue>, TargetError> {
    match value {
        None | Some(JsonValue::Null | JsonValue::Bool(false)) => Ok(Vec::new()),
        Some(JsonValue::String(text)) if text.is_empty() => Ok(Vec::new()),
        Some(JsonValue::String(text)) => Ok(text
            .split(',')
            .map(|part| JsonValue::String(part.trim().to_owned()))
            .collect()),
        Some(JsonValue::Array(items)) => Ok(items),
        Some(JsonValue::Number(number)) if number.as_f64() == Some(0.0_f64) => Ok(Vec::new()),
        Some(JsonValue::Object(fields)) if fields.is_empty() => Ok(Vec::new()),
        Some(JsonValue::Bool(true) | JsonValue::Number(_) | JsonValue::Object(_)) => {
            Err(TargetError::InvalidType)
        }
    }
}

#[derive(Debug, Error)]
enum TargetError {
    #[error("target_model_names must be a comma-separated string or list of model names")]
    InvalidType,
}

#[derive(Serialize)]
struct SelectionError {
    detail: Detail,
}

#[derive(Serialize)]
struct Detail {
    error: String,
}

pub(crate) fn selection_error(data: &Object, source: &str) -> Option<Response> {
    let key = [
        "embedding_model",
        "litellm_credential_name",
        "litellm_embedding_config",
        "litellm_embedding_model",
    ]
    .into_iter()
    .find(|name| data.contains_key(*name))?;
    let error = format!(
        "'{key}' cannot be set in {source}. Embedding configuration comes from the vector store's server-side registration."
    );
    let body = SelectionError {
        detail: Detail { error },
    };
    Some((StatusCode::BAD_REQUEST, Json(body)).into_response())
}
