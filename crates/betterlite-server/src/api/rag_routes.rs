mod ingest;
mod prepare;
mod query;
pub mod services;
mod stream;
mod tests;

use std::sync::Arc;

use axum::extract::DefaultBodyLimit;
use axum::http::{StatusCode, request::Parts};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use axum::{Json, Router};
use betterlite_auth::auth_resource_grants::managed_rows::{
    ManagedVectorStoreCache, ManagedVectorStoreRows,
};
use betterlite_auth::identity_grants::loaders::TeamLoader;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::ui_session_identity::UiSessionTeams;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::managed_store_access::lookup::ManagedStoreLookup;
use betterlite_core::api::vector_store_access::VectorStoreAccess;
use betterlite_core::api::vector_store_access::auth::ObjectPermissionLookup;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use betterlite_core::rag::store_authorization::{AuthorizedStores, authorize_nested};
use betterlite_error::envelope::DetailBody;
use serde::Serialize;

use self::services::{Calls, Persistence};
use crate::api::vector_management_read::caller::CallerView;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::sse_data_generator::types::StreamCleanup;
use crate::state::ServerState;

pub struct RagRoutes {
    pub server: Arc<ServerState>,
    pub version: String,
    pub calls: Arc<dyn Calls>,
    pub save: Option<Arc<dyn Persistence>>,
    pub stores: StoreAccess,
    pub cleanup: Arc<dyn StreamCleanup<UserAPIKeyAuth>>,
}

pub struct StoreAccess {
    pub registry: Option<Arc<VectorStoreRegistry>>,
    pub database: bool,
    pub cache: Arc<dyn ManagedVectorStoreCache>,
    pub rows: Arc<dyn ManagedVectorStoreRows>,
    pub permissions: Arc<dyn ObjectPermissionLookup>,
    pub teams: Arc<dyn TeamLoader>,
    pub sessions: Arc<dyn UiSessionTeams>,
}

pub fn routes(state: RagRoutes) -> Router {
    Router::new()
        .route("/rag/ingest", post(ingest::rag_ingest))
        .route("/v1/rag/ingest", post(ingest::rag_ingest))
        .route("/rag/query", post(query::rag_query))
        .route("/v1/rag/query", post(query::rag_query))
        .layer(DefaultBodyLimit::max(ApiLimits::default().max_json_bytes))
        .with_state(Arc::new(state))
}

type Handled<T> = Result<T, Box<Response>>;

fn caller(parts: &Parts) -> Handled<UserAPIKeyAuth> {
    if let Some(key) = parts.extensions.get::<UserAPIKeyAuth>() {
        return Ok(key.clone());
    }
    let identity = parts
        .extensions
        .get::<AuthContext>()
        .ok_or_else(|| Box::new(unauthenticated()))?;
    CallerView::from_principal(&identity.principal)
        .map(|view| view.key)
        .map_err(|error| Box::new(error.into_response()))
}

impl RagRoutes {
    async fn authorize(
        &self,
        payload: &JsonValue,
        key: &UserAPIKeyAuth,
    ) -> Handled<AuthorizedStores> {
        let stores = &self.stores;
        let lookup = ManagedStoreLookup {
            registry: stores.registry.as_deref(),
            database: stores.database,
            cache: stores.cache.as_ref(),
            rows: stores.rows.as_ref(),
        };
        let access = VectorStoreAccess {
            permissions: stores.permissions.as_ref(),
            teams: stores.teams.as_ref(),
            session_teams: stores.sessions.as_ref(),
        };
        let depth = self.server.auth_model_patterns.max_recurse_depth;
        authorize_nested(payload, depth, &lookup, &access, key)
            .await
            .map_err(|error| {
                let status = StatusCode::from_u16(error.status())
                    .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                let body = DetailBody {
                    detail: error.detail(),
                };
                Box::new((status, Json(body)).into_response())
            })
    }
}

#[derive(Serialize)]
struct Detail {
    error: String,
}

fn rejection(status: StatusCode, error: String) -> Box<Response> {
    let body = DetailBody {
        detail: Detail { error },
    };
    Box::new((status, Json(body)).into_response())
}

fn invalid<E: ToString>(error: E) -> Box<Response> {
    let body = DetailBody {
        detail: Detail {
            error: error.to_string(),
        },
    };
    Box::new((StatusCode::BAD_REQUEST, Json(body)).into_response())
}
