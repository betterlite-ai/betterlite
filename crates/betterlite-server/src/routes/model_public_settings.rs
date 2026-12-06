use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use betterlite_db::database_replica::availability::Availability;
use betterlite_server_management::model_public_settings::error::UpdateError;
use betterlite_server_management::model_public_settings::request::{
    UpdatePublicModelGroupsRequest, UpdateUsefulLinksRequest,
};
use betterlite_server_management::model_public_settings::service::{
    Caller, Memory, ModelPublicSettings,
};
use betterlite_server_management::model_public_settings::store::{
    DatabaseSettingsStore, DisconnectedStore, SettingsStore,
};
use indexmap::IndexMap;
use serde::Serialize;

use crate::app::spend::cli_writer_store;
use crate::auth::auth_identity::AuthContext;
use crate::plugin_routes::routes::caller_identity;
use crate::search_tool_routes::body::decode_body;
use crate::state::ServerState;
use crate::tracing_routes::router::unauthenticated;

mod tests;

pub(crate) const MAKE_PUBLIC_PATH: &str = "/model_group/make_public";
pub(crate) const USEFUL_LINKS_PATH: &str = "/model_hub/update_useful_links";
const PROXY_ERROR_TYPE: &str = "internal_server_error";
const PROXY_ERROR_CODE: &str = "500";

#[derive(Clone, Copy)]
enum Operation {
    PublicGroups,
    UsefulLinks,
}

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    Router::new()
        .route(
            MAKE_PUBLIC_PATH,
            post(handle).layer(Extension(Operation::PublicGroups)),
        )
        .route(
            USEFUL_LINKS_PATH,
            post(handle).layer(Extension(Operation::UsefulLinks)),
        )
        .with_state(build(state))
}

// The typed litellm_settings the config crate resolved seeds litellm.public_model_groups and the DB flag
fn build(state: &Arc<ServerState>) -> Arc<ModelPublicSettings> {
    let settings = &state.config.sections.model_public_settings;
    let initial = Memory {
        public_model_groups: settings.public_model_groups.clone(),
        useful_links: IndexMap::new(),
    };
    let store: Arc<dyn SettingsStore> = match cli_writer_store(state) {
        Some(store) => Arc::new(DatabaseSettingsStore {
            store,
            availability: Availability::default(),
        }),
        None => Arc::new(DisconnectedStore),
    };
    Arc::new(ModelPublicSettings::new(
        store,
        initial,
        settings.store_model_in_db,
    ))
}

async fn handle(
    State(settings): State<Arc<ModelPublicSettings>>,
    Extension(operation): Extension<Operation>,
    auth: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let Some(Extension(context)) = auth else {
        return unauthenticated();
    };
    let identity = match caller_identity(&context.principal) {
        Ok(identity) => identity,
        Err(error) => return proxy_exception(&error.to_string()),
    };
    let caller = Caller {
        user_role: identity.user_role,
        user_id: identity.user_id,
    };
    match operation {
        Operation::PublicGroups => match decode_body::<UpdatePublicModelGroupsRequest>(&body) {
            Ok(request) => respond(
                settings
                    .update_public_groups(&caller, request.model_groups)
                    .await,
            ),
            Err(error) => error.into_response(),
        },
        Operation::UsefulLinks => match decode_body::<UpdateUsefulLinksRequest>(&body) {
            Ok(request) => respond(
                settings
                    .update_useful_links(&caller, request.useful_links)
                    .await,
            ),
            Err(error) => error.into_response(),
        },
    }
}

fn respond<T: Serialize>(result: Result<T, UpdateError>) -> Response {
    match result {
        Ok(response) => (StatusCode::OK, Json(response)).into_response(),
        Err(error) => failure(&error),
    }
}

// LiteLLM answers its two guards with detail.error and wraps every other failure in a ProxyException
fn failure(error: &UpdateError) -> Response {
    match error {
        UpdateError::Forbidden { .. } => (
            StatusCode::FORBIDDEN,
            Json(ObjectDetail {
                detail: ErrorObject {
                    error: error.to_string(),
                },
            }),
        )
            .into_response(),
        UpdateError::StoreModelInDbDisabled => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ObjectDetail {
                detail: ErrorObject {
                    error: error.to_string(),
                },
            }),
        )
            .into_response(),
        UpdateError::SectionNotObject | UpdateError::Store(_) => {
            proxy_exception(&error.to_string())
        }
    }
}

// LiteLLM's catch-all logs the public-model-groups text in both endpoints and answers a ProxyException 500
fn proxy_exception(message: &str) -> Response {
    tracing::error!("Error updating public model groups: {message}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ProxyErrorBody {
            error: ProxyErrorFields {
                message: format!("Error updating public model groups: {message}"),
                kind: PROXY_ERROR_TYPE,
                param: None,
                code: PROXY_ERROR_CODE,
            },
        }),
    )
        .into_response()
}

#[derive(Serialize)]
struct ErrorObject {
    error: String,
}

#[derive(Serialize)]
struct ObjectDetail {
    detail: ErrorObject,
}

#[derive(Serialize)]
struct ProxyErrorBody {
    error: ProxyErrorFields,
}

#[derive(Serialize)]
struct ProxyErrorFields {
    message: String,
    #[serde(rename = "type")]
    kind: &'static str,
    param: Option<String>,
    code: &'static str,
}
