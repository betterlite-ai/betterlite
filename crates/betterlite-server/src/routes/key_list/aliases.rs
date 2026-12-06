use std::sync::Arc;

use axum::Json;
use axum::extract::{Extension, RawQuery, State};
use axum::http::{HeaderMap, Method};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::database_replica::availability::Availability;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_server_management::key_list::aliases::{
    AliasStore, KeyAliasesResponse, run_aliases,
};
use betterlite_server_management::key_list::error::http_exception;
use betterlite_server_management::key_list::query::{AliasesParams, parse_aliases_query};

use crate::app::spend::cli_writer_store;
use crate::auth::auth_identity::AuthContext;
use crate::key_list_filters::postgres::PostgresKeyListFiltersStore;
use crate::state::ServerState;
use crate::team_access::caller::TeamCaller;

use super::scope::ProductionAliasScope;
use super::store::PostgresAliasStore;
use super::support::{RouteRequest, manage, validation_response};

const ALIASES_PATH: &str = "/key/aliases";

// the route wiring and its adapters are proven by the oracle cases in tools/oracle/cases/management/key-list over HTTP, which nextest never mounts
#[cfg_attr(test, mutants::skip)]
pub(super) async fn key_aliases(
    State(state): State<Arc<ServerState>>,
    caller: Option<Extension<AuthContext>>,
    method: Method,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Response {
    let params = match parse_aliases_query(raw.as_deref().unwrap_or_default()) {
        Ok(params) => params,
        Err(issues) => return validation_response(issues),
    };
    let request = RouteRequest {
        method: &method,
        path: ALIASES_PATH,
        headers: &headers,
    };
    let body_state = Arc::clone(&state);
    let outcome = manage(
        &state,
        &caller,
        request,
        "key_aliases",
        move |auth| async move { execute_aliases(&body_state, &auth, params).await },
    )
    .await;
    match outcome {
        Ok(response) => Json(response).into_response(),
        Err(response) => response,
    }
}

#[cfg_attr(test, mutants::skip)]
async fn execute_aliases(
    state: &Arc<ServerState>,
    auth: &UserAPIKeyAuth,
    params: AliasesParams,
) -> Result<KeyAliasesResponse, ProxyException> {
    let caller = TeamCaller::try_from(auth)
        .map_err(|error| http_exception(format!("Authentication Error, {error}"), 500))?;
    let store = cli_writer_store(state);
    let availability = Availability::default();
    let alias_store = store.as_deref().map(|store| PostgresAliasStore {
        writer: store,
        reader: store,
        availability: &availability,
    });
    let filters = store.as_deref().map(|store| PostgresKeyListFiltersStore {
        store: store.clone(),
    });
    let scope = ProductionAliasScope {
        caller: &caller,
        filters: filters.as_ref(),
    };
    let source = alias_store.as_ref().map(|store| store as &dyn AliasStore);
    run_aliases(source, &scope, &caller, params).await
}
