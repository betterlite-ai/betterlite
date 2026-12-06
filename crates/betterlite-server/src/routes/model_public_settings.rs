use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use betterlite_auth::auth_key_lookup::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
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
use crate::search_tool_routes::body::decode_body;
use crate::state::ServerState;
use crate::tracing_routes::router::unauthenticated;

pub(crate) const MAKE_PUBLIC_PATH: &str = "/model_group/make_public";
pub(crate) const USEFUL_LINKS_PATH: &str = "/model_hub/update_useful_links";
const PROXY_ERROR_TYPE: &str = "internal_server_error";
const PROXY_ERROR_CODE: &str = "500";

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    Router::new()
        .route(MAKE_PUBLIC_PATH, post(update_public_model_groups))
        .route(USEFUL_LINKS_PATH, post(update_useful_links))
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

async fn update_public_model_groups(
    State(settings): State<Arc<ModelPublicSettings>>,
    caller: Option<Extension<UserAPIKeyAuth>>,
    body: Bytes,
) -> Response {
    let Some(caller) = caller else {
        return unauthenticated();
    };
    let request = match decode_body::<UpdatePublicModelGroupsRequest>(&body) {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    match settings
        .update_public_groups(&caller_from(&caller), request.model_groups)
        .await
    {
        Ok(response) => (StatusCode::OK, Json(response)).into_response(),
        Err(error) => failure(&error),
    }
}

async fn update_useful_links(
    State(settings): State<Arc<ModelPublicSettings>>,
    caller: Option<Extension<UserAPIKeyAuth>>,
    body: Bytes,
) -> Response {
    let Some(caller) = caller else {
        return unauthenticated();
    };
    let request = match decode_body::<UpdateUsefulLinksRequest>(&body) {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    match settings
        .update_useful_links(&caller_from(&caller), request.useful_links)
        .await
    {
        Ok(response) => (StatusCode::OK, Json(response)).into_response(),
        Err(error) => failure(&error),
    }
}

fn caller_from(token: &UserAPIKeyAuth) -> Caller {
    let identity = key_identity(token);
    Caller {
        user_role: identity.user_role,
        user_id: identity.user_id,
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
            tracing::error!("Error updating public model groups: {error}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ProxyErrorBody {
                    error: ProxyErrorFields {
                        message: format!("Error updating public model groups: {error}"),
                        kind: PROXY_ERROR_TYPE,
                        param: None,
                        code: PROXY_ERROR_CODE,
                    },
                }),
            )
                .into_response()
        }
    }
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
