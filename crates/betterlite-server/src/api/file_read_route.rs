use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Request, State};
use axum::response::Response;
use axum::routing::get;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::ModelGrant;

use self::flow::Start;
use self::ports::{FileReadState, ReadKey};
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
pub const FILE_PATH: &str = "/files/{*file_id}";
pub const V1_FILE_PATH: &str = "/v1/files/{*file_id}";
pub const PROVIDER_FILE_PATH: &str = "/{provider}/v1/files/{*file_id}";

pub(crate) trait FileReadCatalog: CredentialCatalog + Send + Sync + 'static {}

impl<Catalog> FileReadCatalog for Catalog where Catalog: CredentialCatalog + Send + Sync + 'static {}

pub(crate) trait FileReadGrants<Catalog>:
    ModelGrant<Catalog, Error = betterlite_error::proxy_exception::ProxyException>
    + Send
    + Sync
    + 'static
where
    Catalog: FileReadCatalog,
{
}

impl<Catalog, Grants> FileReadGrants<Catalog> for Grants
where
    Catalog: FileReadCatalog,
    Grants: ModelGrant<Catalog, Error = betterlite_error::proxy_exception::ProxyException>
        + Send
        + Sync
        + 'static,
{
}

pub fn routes<Catalog, Grants>(state: Arc<FileReadState<Catalog, Grants>>) -> Router
where
    Catalog: FileReadCatalog,
    Grants: FileReadGrants<Catalog>,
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

fn serve<Catalog, Grants>(
    State(state): State<Arc<FileReadState<Catalog, Grants>>>,
    params: Option<Path<HashMap<String, String>>>,
    request: Request,
) -> impl Future<Output = Response> + Send
where
    Catalog: FileReadCatalog,
    Grants: FileReadGrants<Catalog>,
{
    async move {
        let Some((principal, auth)) = authorize(&request) else {
            return fine_tuning_reply::unauthenticated();
        };
        let (parts, body) = request.into_parts();
        let query = match request::decode(&parts.uri) {
            Ok(query) => query,
            Err(response) => return response,
        };
        let params = params.map(|Path(values)| values).unwrap_or_default();
        let start = Start {
            state: state.as_ref(),
            principal: &principal,
            auth: &auth,
            key: ReadKey::from_auth(&auth),
            parts: &parts,
            body,
        };
        let provider_path = params.get("provider").map(String::as_str);
        match params.get("file_id") {
            Some(file_id) => retrieve::run(start, file_id.clone(), provider_path, query).await,
            None => list::run(start, provider_path, query).await,
        }
    }
}

fn authorize(request: &Request) -> Option<(Principal, UserAPIKeyAuth)> {
    let identity = request.extensions().get::<AuthContext>().cloned()?;
    let auth = default_management_auth(identity.principal.source_key.0.as_ref()).ok()?;
    Some((identity.principal, auth))
}
