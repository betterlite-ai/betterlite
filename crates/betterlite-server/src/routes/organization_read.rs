use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, RawQuery, State};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use betterlite_server_management::organization_read::{
    OrgAccessCheck, OrganizationAccessFailure, OrganizationCaller, OrganizationReadError,
    OrganizationReadStore, PostgresOrganizationStore, RequestValidationError, info_get_response,
    info_post_response, list_response,
};

use crate::app::spend::cli_writer_store;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::{AuthenticationFailure, authentication_error};
use crate::organization_create::access::{DatabaseUserLookup, OrgAccessError, verify_org_access};
use crate::organization_create::caller::OrgCaller;
use crate::state::ServerState;

const LIST_PATH: &str = "/organization/list";
const INFO_PATH: &str = "/organization/info";

struct ReadState {
    database: Option<Arc<PostgresStore>>,
    store: Option<Arc<dyn OrganizationReadStore>>,
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let database = cli_writer_store(state);
    let store: Option<Arc<dyn OrganizationReadStore>> = database.as_ref().map(|database| {
        let read: Arc<dyn OrganizationReadStore> = Arc::new(PostgresOrganizationStore {
            store: Arc::clone(database),
        });
        read
    });
    Router::new()
        .route(LIST_PATH, get(list))
        .route(INFO_PATH, get(info).post(deprecated_info))
        .with_state(Arc::new(ReadState { database, store }))
}

// B826's _verify_org_access on the request's caller, mapped to the read handler's failure kinds
struct CallerAccess<'database> {
    caller: OrgCaller,
    database: Option<&'database PostgresStore>,
}

#[async_trait]
impl OrgAccessCheck for CallerAccess<'_> {
    #[cfg_attr(test, mutants::skip)]
    async fn verify(&self, organization_id: &str) -> Result<(), OrganizationAccessFailure> {
        let Some(database) = self.database else {
            return Err(OrganizationAccessFailure::Unavailable);
        };
        let lookup = DatabaseUserLookup { store: database };
        match verify_org_access(organization_id, &self.caller, &lookup).await {
            Ok(()) => Ok(()),
            Err(OrgAccessError::Denied) => Err(OrganizationAccessFailure::Denied),
            Err(
                OrgAccessError::DatabaseNotConnected
                | OrgAccessError::Session(_)
                | OrgAccessError::MembershipRead(_)
                | OrgAccessError::Record(_),
            ) => Err(OrganizationAccessFailure::Unavailable),
        }
    }
}

#[cfg_attr(test, mutants::skip)]
async fn list(
    State(state): State<Arc<ReadState>>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let Some(Extension(context)) = caller else {
        return authentication_error(&AuthenticationFailure::Missing);
    };
    let server_caller = match OrgCaller::from_principal(&context.principal) {
        Ok(server_caller) => server_caller,
        Err(error) => return OrganizationReadError::Caller(error).into_response(),
    };
    let caller = OrganizationCaller {
        user_id: server_caller.user_id,
        admin_view: server_caller.admin_view,
    };
    list_response(state.store.as_deref(), Some(&caller), raw_query.as_deref()).await
}

#[cfg_attr(test, mutants::skip)]
async fn info(
    State(state): State<Arc<ReadState>>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let Some(Extension(context)) = caller else {
        return authentication_error(&AuthenticationFailure::Missing);
    };
    let server_caller = match OrgCaller::from_principal(&context.principal) {
        Ok(server_caller) => server_caller,
        Err(error) => return OrganizationReadError::Caller(error).into_response(),
    };
    let caller = OrganizationCaller {
        user_id: server_caller.user_id.clone(),
        admin_view: server_caller.admin_view,
    };
    let access = CallerAccess {
        caller: server_caller,
        database: state.database.as_deref(),
    };
    info_get_response(
        state.store.as_deref(),
        &access,
        Some(&caller),
        raw_query.as_deref(),
    )
    .await
}

#[cfg_attr(test, mutants::skip)]
async fn deprecated_info(
    State(state): State<Arc<ReadState>>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let Some(Extension(context)) = caller else {
        return authentication_error(&AuthenticationFailure::Missing);
    };
    let server_caller = match OrgCaller::from_principal(&context.principal) {
        Ok(server_caller) => server_caller,
        Err(error) => return OrganizationReadError::Caller(error).into_response(),
    };
    let caller = OrganizationCaller {
        user_id: server_caller.user_id.clone(),
        admin_view: server_caller.admin_view,
    };
    let access = CallerAccess {
        caller: server_caller,
        database: state.database.as_deref(),
    };
    if body.is_empty() {
        return RequestValidationError::MissingBody.into_response();
    }
    let decoded = match serde_json::from_slice::<Json>(&body) {
        Ok(decoded) => decoded,
        Err(error) => {
            return RequestValidationError::InvalidJson {
                message: error.to_string(),
            }
            .into_response();
        }
    };
    info_post_response(state.store.as_deref(), &access, Some(&caller), &decoded).await
}
