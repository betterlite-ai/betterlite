use std::collections::HashMap;
use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Request, State};
use axum::handler::Handler;
use axum::response::Response;
use axum::routing::get;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::file_content_route::content_file_id;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::ModelGrant;
use betterlite_error::proxy_exception::ProxyException;

use self::flow::Start;
use self::ports::{FileReadState, ReadKey};
use crate::api::file_content_route::handler::content;
use crate::api::file_content_route::state::FileContentState;
use crate::api::fine_tuning_reply;
use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::default_management_auth;

mod errors;
mod flow;
mod list;
pub mod ports;
pub(crate) mod production;
mod request;
mod retrieve;
mod team;
mod tests;

pub const FILES_PATH: &str = "/files";
pub const V1_FILES_PATH: &str = "/v1/files";
pub const PROVIDER_FILES_PATH: &str = "/{provider}/v1/files";
pub const FILE_PATH: &str = "/files/{*rest}";
pub const V1_FILE_PATH: &str = "/v1/files/{*rest}";
pub const PROVIDER_FILE_PATH: &str = "/{provider}/v1/files/{*rest}";

struct SharedRoutesState<ContentCatalog, ContentGrants> {
    read: Option<Arc<production::ProductionState>>,
    content: Arc<FileContentState<ContentCatalog, ContentGrants>>,
}

pub(crate) fn routes<ContentCatalog, ContentGrants>(
    read: Arc<production::ProductionState>,
    content: Arc<FileContentState<ContentCatalog, ContentGrants>>,
) -> Router
where
    ContentCatalog: CredentialCatalog<Error = ProxyException> + Send + Sync + 'static,
    ContentGrants: ModelGrant<ContentCatalog, Error = ProxyException> + Send + Sync + 'static,
{
    shared_routes(Arc::new(SharedRoutesState {
        read: Some(read),
        content,
    }))
}

#[cfg(test)]
pub(crate) fn content_routes<ContentCatalog, ContentGrants>(
    content: Arc<FileContentState<ContentCatalog, ContentGrants>>,
) -> Router
where
    ContentCatalog: CredentialCatalog<Error = ProxyException> + Send + Sync + 'static,
    ContentGrants: ModelGrant<ContentCatalog, Error = ProxyException> + Send + Sync + 'static,
{
    shared_routes(Arc::new(SharedRoutesState {
        read: None,
        content,
    }))
}

fn shared_routes<ContentCatalog, ContentGrants>(
    state: Arc<SharedRoutesState<ContentCatalog, ContentGrants>>,
) -> Router
where
    ContentCatalog: CredentialCatalog<Error = ProxyException> + Send + Sync + 'static,
    ContentGrants: ModelGrant<ContentCatalog, Error = ProxyException> + Send + Sync + 'static,
{
    Router::new()
        .route(
            FILES_PATH,
            get(shared_serve::<ContentCatalog, ContentGrants>),
        )
        .route(
            V1_FILES_PATH,
            get(shared_serve::<ContentCatalog, ContentGrants>),
        )
        .route(
            PROVIDER_FILES_PATH,
            get(shared_serve::<ContentCatalog, ContentGrants>),
        )
        .route(
            FILE_PATH,
            get(shared_serve::<ContentCatalog, ContentGrants>),
        )
        .route(
            V1_FILE_PATH,
            get(shared_serve::<ContentCatalog, ContentGrants>),
        )
        .route(
            PROVIDER_FILE_PATH,
            get(shared_serve::<ContentCatalog, ContentGrants>),
        )
        .with_state(state)
}

async fn shared_serve<ContentCatalog, ContentGrants>(
    State(state): State<Arc<SharedRoutesState<ContentCatalog, ContentGrants>>>,
    params: Option<Path<HashMap<String, String>>>,
    request: Request,
) -> Response
where
    ContentCatalog: CredentialCatalog<Error = ProxyException> + Send + Sync + 'static,
    ContentGrants: ModelGrant<ContentCatalog, Error = ProxyException> + Send + Sync + 'static,
{
    let rest = params.as_ref().and_then(|Path(values)| values.get("rest"));
    match (
        rest.and_then(|value| content_file_id(value)),
        state.read.as_ref(),
    ) {
        (Some(_), _) | (None, None) => {
            content::<ContentCatalog, ContentGrants>
                .call(request, Arc::clone(&state.content))
                .await
        }
        (None, Some(read_state)) => {
            serve::<production::catalog::ConfigCatalog, production::catalog::ConfigGrants>
                .call(request, Arc::clone(read_state))
                .await
        }
    }
}

async fn serve<Catalog, Grants>(
    State(state): State<Arc<FileReadState<Catalog, Grants>>>,
    params: Option<Path<HashMap<String, String>>>,
    request: Request,
) -> Response
where
    Catalog: CredentialCatalog + Send + Sync + 'static,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync + 'static,
{
    let Some((principal, auth)) = authorize(&request) else {
        return fine_tuning_reply::unauthenticated();
    };
    let (parts, body) = request.into_parts();
    let query = match request::decode(&parts.uri) {
        Ok(query) => query,
        Err(response) => return *response,
    };
    let path_params = params.map(|Path(values)| values).unwrap_or_default();
    let start = Start {
        state: state.as_ref(),
        principal: &principal,
        auth: &auth,
        key: ReadKey::from_auth(&auth),
        parts: &parts,
        body,
    };
    let provider_path = path_params.get("provider").map(String::as_str);
    match path_params.get("rest") {
        Some(file_id) => retrieve::run(start, file_id.clone(), provider_path, query).await,
        None => list::run(start, provider_path, query).await,
    }
}

fn authorize(request: &Request) -> Option<(Principal, UserAPIKeyAuth)> {
    let identity = request.extensions().get::<AuthContext>().cloned()?;
    let auth = default_management_auth(identity.principal.source_key.0.as_ref()).ok()?;
    Some((identity.principal, auth))
}
