use std::str::FromStr as _;

use betterlite_auth::user_roles::UserRole;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::team_models::error::TeamModelsError;
use betterlite_server_management::team_models::request::TeamModelsRequest;
use betterlite_server_management::team_models::service::{team_model_add, team_model_delete};
use betterlite_server_management::team_models::store::TeamModelStore;
use chrono::Utc;
use serde_json::{Value, json};

use super::support::{FakeCache, FakeStore, access};
use super::{Call, CallerInput, Input, MutationCall, failure};

pub(super) async fn answer(input: &Input) -> HelperResult {
    let mut answers = Vec::with_capacity(input.calls.len());
    for call in &input.calls {
        answers.push(answer_call(call).await?);
    }
    Ok(json!({ "calls": answers }))
}
async fn answer_call(call: &Call) -> HelperResult {
    match call {
        Call::TeamModelAdd(mutation) => mutation_answer(mutation, false).await,
        Call::TeamModelDelete(mutation) => mutation_answer(mutation, true).await,
    }
}
async fn mutation_answer(call: &MutationCall, delete: bool) -> HelperResult {
    let store = FakeStore::new(call.team.as_ref());
    let database = call
        .has_database
        .then_some(&store)
        .map(|found| found as &dyn TeamModelStore);
    let cache = FakeCache::new();
    let access = access(&call.caller);
    let team_caller = team_caller(&call.caller)?;
    let request = TeamModelsRequest {
        team_id: call.request.team_id.clone(),
        models: call.request.models.clone(),
    };
    let result = if delete {
        team_model_delete(
            database,
            Some(&access),
            &cache,
            &team_caller,
            &request,
            Utc::now(),
        )
        .await
    } else {
        team_model_add(
            database,
            Some(&access),
            &cache,
            &team_caller,
            &request,
            Utc::now(),
        )
        .await
    };
    let (ok, status, error) = outcome(result);
    Ok(json!({
        "ok": ok,
        "status": status,
        "error": error,
        "cache": cache.summary(),
    }))
}

fn team_caller(input: &CallerInput) -> Result<TeamCaller, Box<HelperError>> {
    let user_role = match &input.user_role {
        Some(role) => Some(
            UserRole::from_str(role).map_err(|error| failure("ValueError", error.to_string()))?,
        ),
        None => None,
    };
    Ok(TeamCaller {
        user_id: input.user_id.clone(),
        user_role,
        team_id: None,
        team_service_account: false,
    })
}

fn outcome(result: Result<LiteLLMTeamTable, TeamModelsError>) -> (bool, Option<u16>, Value) {
    match result {
        Ok(_) => (true, Some(200_u16), Value::Null),
        Err(error @ TeamModelsError::NoDatabase)
        | Err(error @ TeamModelsError::TeamNotFound { .. })
        | Err(error @ TeamModelsError::Forbidden) => (
            false,
            Some(error.status_code().as_u16()),
            json!({ "error": error.to_string() }),
        ),
        Err(TeamModelsError::Refresh(_)) => (false, None, json!({ "kind": "refresh_failed" })),
        Err(
            TeamModelsError::AccessLookup
            | TeamModelsError::Store(_)
            | TeamModelsError::Record(_)
            | TeamModelsError::Access(_),
        ) => (false, None, json!({ "kind": "internal" })),
    }
}
