use std::collections::HashMap;
use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Request, State};
use axum::response::Response;
use axum::routing::get;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::types::Config;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::ModelGrant;

use self::flow::{Caller, Start};
use self::ports::{FileReadState, ReadKey};
use crate::api::fine_tuning_reply;
use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::default_management_auth;
use crate::state::Shared;

mod errors;
mod flow;
mod list;
pub mod ports;
mod production;
mod request;
mod retrieve;

#[cfg(test)]
mod tests;

pub const FILES_PATH: &str = "/files";
pub const V1_FILES_PATH: &str = "/v1/files";
pub const PROVIDER_FILES_PATH: &str = "/{provider}/v1/files";
pub const FILE_PATH: &str = "/files/{*file_id}";
pub const V1_FILE_PATH: &str = "/v1/files/{*file_id}";
pub const PROVIDER_FILE_PATH: &str = "/{provider}/v1/files/{*file_id}";

// the three listing and three retrieval aliases, unmounted: the app's router owns the mount
pub fn routes<Catalog, Grants>(state: Arc<FileReadState<Catalog, Grants>>) -> Router
where
    Catalog: CredentialCatalog + Send + Sync + 'static,
    Grants: ModelGrant<Catalog> + Send + Sync + 'static,
{
    Router::new()
        .route(FILES_PATH, get(serve::<Catalog, Grants>))
        .route(V1_FILES_PATH, get(serve::<Catalog, Grants>))
        .route(PROVIDER_FILES_PATH, get(serve::<Catalog, Grants>))
        .route(FILE_PATH, get(serve::<Catalog, Grants>))
        .route(V1_FILE_PATH, get(serve::<Catalog, Grants>))
        .route(PROVIDER_FILE_PATH, get(serve::<Catalog, Grants>))
        .with_state(state)
}

// the production state over the loaded config and the app's outbound client
pub(crate) fn production_routes(config: &Config, shared: &Shared) -> Router {
    routes(Arc::new(production::state(config, shared)))
}

// the collection lists and an id path retrieves; FastAPI gets the provider from the path or its query alias
async fn serve<Catalog, Grants>(
    State(state): State<Arc<FileReadState<Catalog, Grants>>>,
    params: Option<Path<HashMap<String, String>>>,
    request: Request,
) -> Response
where
    Catalog: CredentialCatalog + Send + Sync + 'static,
    Grants: ModelGrant<Catalog> + Send + Sync + 'static,
{
    let Some((principal, auth)) = authorize(&request) else {
        return fine_tuning_reply::unauthenticated();
    };
    let (parts, body) = request.into_parts();
    let query = match request::decode(&parts.uri) {
        Ok(query) => query,
        Err(response) => return response,
    };
    let params = params.map(|Path(values)| values).unwrap_or_default();
    let caller = Caller {
        principal: &principal,
        auth: &auth,
    };
    let start = Start {
        state: state.as_ref(),
        caller: &caller,
        key: ReadKey::from_auth(&auth),
        parts: &parts,
        body,
    };
    match params.get("file_id") {
        Some(file_id) => {
            retrieve::run(
                start,
                file_id.clone(),
                params.get("provider").map(String::as_str),
                query,
            )
            .await
        }
        None => list::run(start, query).await,
    }
}

fn authorize(request: &Request) -> Option<(Principal, UserAPIKeyAuth)> {
    let identity = request.extensions().get::<AuthContext>().cloned()?;
    let auth = default_management_auth(identity.principal.source_key.0.as_ref()).ok()?;
    Some((identity.principal, auth))
}
