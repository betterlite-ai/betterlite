use std::sync::Arc;

use axum::Json;
use axum::extract::{Extension, RawQuery, State};
use axum::http::{HeaderMap, Method};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_server_base::management_admins::adapters::PostgresTeamReads;
use betterlite_server_management::key_list::error::http_exception;
use betterlite_server_management::key_list::list::run_list;
use betterlite_server_management::key_list::query::{KeyListParams, parse_key_list_query};
use betterlite_server_management::key_query_plan::response::KeyListResponseObject;
use chrono::Utc;

use crate::app::spend::cli_writer_store;
use crate::auth::auth_identity::AuthContext;
use crate::key_list_filters::postgres::PostgresKeyListFiltersStore;
use crate::state::ServerState;
use crate::team_access::caller::TeamCaller;

use super::scope::ProductionListScope;
use super::support::{RouteRequest, manage, team_lookup, validation_response};

const LIST_PATH: &str = "/key/list";

// the route wiring and its adapters are proven by the oracle cases in tools/oracle/cases/management/key-list over HTTP, which nextest never mounts
#[cfg_attr(test, mutants::skip)]
pub(super) async fn list_keys(
    State(state): State<Arc<ServerState>>,
    caller: Option<Extension<AuthContext>>,
    method: Method,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Response {
    let params = match parse_key_list_query(raw.as_deref().unwrap_or_default()) {
        Ok(params) => params,
        Err(issues) => return validation_response(issues),
    };
    let request = RouteRequest {
        method: &method,
        path: LIST_PATH,
        headers: &headers,
    };
    let body_state = Arc::clone(&state);
    let outcome = manage(
        &state,
        &caller,
        request,
        "list_keys",
        move |auth| async move { execute_list(&body_state, &auth, params).await },
    )
    .await;
    match outcome {
        Ok(response) => Json(response).into_response(),
        Err(response) => *response,
    }
}

#[cfg_attr(test, mutants::skip)]
async fn execute_list(
    state: &Arc<ServerState>,
    auth: &UserAPIKeyAuth,
    params: KeyListParams,
) -> Result<KeyListResponseObject, Box<ProxyException>> {
    let team_caller = TeamCaller::try_from(auth)
        .map_err(|error| http_exception(format!("Authentication Error, {error}"), 500))?;
    let store = cli_writer_store(state);
    let availability = Availability::default();
    let client = store.as_deref().map(|store| PrismaClient {
        writer: store,
        reader: store,
        availability: &availability,
    });
    let filters = store.as_deref().map(|store| PostgresKeyListFiltersStore {
        store: store.clone(),
    });
    let team_reads = store.as_deref().map(|store| PostgresTeamReads {
        store: store.clone(),
    });
    let teams = store
        .as_deref()
        .map(|_store| team_lookup(state, auth))
        .transpose()?;
    let scope = ProductionListScope {
        auth,
        team_caller: &team_caller,
        filters: filters.as_ref(),
        team_reads: team_reads.as_ref(),
        teams: teams.as_deref(),
    };
    run_list(client.as_ref(), &scope, &team_caller, params, Utc::now()).await
}
