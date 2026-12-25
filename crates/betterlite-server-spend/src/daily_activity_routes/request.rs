use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::Extension;
use axum::response::Response;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_attribution::history::recovery::SpendLogHistory;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::caller_identity::caller_identity;
use betterlite_server_base::error_body::unauthenticated;
use betterlite_server_base::proxy_helpers::checks::ProxyCheckError;

use crate::daily_activity_common::dependencies::daily_activity_dependencies;
use crate::daily_activity_routes::DailyActivityRouteState;
use crate::daily_activity_routes::error::{FailureLine, RouteCallerError, RouteError};
use crate::daily_activity_routes::repository::RepositorySource;

// What the route needs after the dependency step: the caller's key, the user lookup and the repository the read runs through
pub(super) struct RequestSource {
    pub(super) database: Option<Arc<PostgresStore>>,
    pub(super) lookup: Arc<UserLookup>,
    pub(super) repository: RepositorySource,
}

pub(super) struct Prepared {
    pub(super) auth: UserAPIKeyAuth,
    pub(super) source: RequestSource,
}

// the caller and the database dependencies run before any parameter issue, so a missing database beats the 422
pub(super) fn prepare(
    caller: Option<Extension<AuthContext>>,
    state: &DailyActivityRouteState,
    line: FailureLine,
) -> Result<Prepared, Box<Response>> {
    let Some(Extension(context)) = caller else {
        return Err(Box::new(unauthenticated()));
    };
    let auth = match caller_auth(&context.principal) {
        Ok(auth) => auth,
        Err(error) => return Err(Box::new(RouteError::from(error).into_response(line))),
    };
    let source = match request_source(state) {
        Ok(source) => source,
        Err(error) => return Err(Box::new(RouteError::from(error).into_response(line))),
    };
    Ok(Prepared { auth, source })
}

// get_daily_activity_repository and get_daily_activity_prisma_client: both fail with the db_not_connected text when the writer pool is absent
fn request_source(state: &DailyActivityRouteState) -> Result<RequestSource, ProxyCheckError> {
    let store = state
        .database
        .as_ref()
        .map_or(PostgresStore { pool: None }, |database| {
            database.as_ref().clone()
        });
    let dependencies = daily_activity_dependencies(
        state.database.as_ref(),
        store,
        Arc::new(SpendLogHistory::default()),
    )?;
    let Some(lookup) = state.lookup.as_ref() else {
        return Err(ProxyCheckError::Database {
            message: CommonProxyErrors::DbNotConnectedError.as_str().to_owned(),
        });
    };
    let database = state.database.clone();
    let repository = state.repository.as_ref().map_or_else(
        || RepositorySource::Built(dependencies),
        |test| RepositorySource::Test(Arc::clone(test)),
    );
    Ok(RequestSource {
        database,
        lookup: Arc::clone(lookup),
        repository,
    })
}

// user_api_key_auth hands the handlers the key record, or the principal's identity when the request carries a JWT with none
fn caller_auth(principal: &Principal) -> Result<UserAPIKeyAuth, RouteCallerError> {
    if let Some(key) = principal.source_key.0.as_ref() {
        return Ok(key.clone());
    }
    let identity = caller_identity(principal)?;
    let mut fields = BTreeMap::new();
    if let Some(role) = identity.user_role {
        fields.insert("user_role".to_owned(), JsonData::String(role));
    }
    Ok(UserAPIKeyAuth::construct(AuthInput::Dict(fields))?)
}
