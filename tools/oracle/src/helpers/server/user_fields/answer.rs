use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::auth_user_lookup::DefaultUserParams;
use betterlite_config::sections::password_policy;
use betterlite_config::sections::user_fields::Settings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_server_management::password_policy::breach::BreachChecker;
use betterlite_server_management::user_fields::duplicates::{
    DuplicateConflict, DuplicateError, DuplicateField, check_duplicate_user_field,
};
use betterlite_server_management::user_fields::membership::add_user_to_team;
use betterlite_server_management::user_fields::new_user::update_new_user_params;
use betterlite_server_management::user_fields::password::{
    PasswordDeps, PasswordFieldError, hash_password_in_dict,
};
use betterlite_server_management::user_fields::projections::{
    fetch_user_team_ids, get_team_from_list, holds_org_admin,
};
use betterlite_server_management::user_fields::strip::strip_password_from_response;
use serde_json::{Number, Value, json};

use super::support::{
    FixedHasher, RecordedDuplicates, ScriptedTeamAdder, ScriptedTeams, recorded_query,
};
use super::types::{Call, DuplicateKind, FailureKind, Input};

pub(crate) async fn answer(input: &Input) -> HelperResult {
    let mut outcomes = Vec::with_capacity(input.calls.len());
    for call in &input.calls {
        outcomes.push(outcome(call).await?);
    }
    Ok(Value::Array(outcomes))
}

async fn outcome(call: &Call) -> HelperResult {
    match call {
        Call::Password { data, prevalidated } => Ok(password_outcome(data, *prevalidated).await),
        Call::StripPassword { response } => Ok(strip_outcome(response)),
        Call::NewUser {
            data,
            user_role,
            defaults,
            max_budget,
            budget_duration,
        } => Ok(new_user_outcome(
            data,
            *user_role,
            defaults.as_ref(),
            max_budget.as_ref(),
            budget_duration.as_deref(),
        )),
        Call::Duplicate {
            field,
            value,
            stored,
            connected,
        } => Ok(duplicate_outcome(*field, value.as_deref(), stored.as_deref(), *connected).await),
        Call::TeamAdd {
            user_id,
            caller,
            team_id,
            failure,
        } => team_add_outcome(user_id, caller, team_id, *failure).await,
        Call::FetchTeams { user_id, teams } => fetch_teams_outcome(user_id, teams.as_ref()).await,
        Call::TeamFromList { teams, team_id } => {
            Ok(team_from_list_outcome(teams.as_deref(), team_id))
        }
        Call::OrgAdmin {
            user,
            organization_id,
        } => Ok(json!({"holds": holds_org_admin(user.as_deref(), organization_id)})),
    }
}

fn strip_outcome(response: &JsonData) -> Value {
    let mut stripped = response.clone();
    strip_password_from_response(&mut stripped);
    json!(stripped)
}

fn team_from_list_outcome(teams: Option<&[LiteLLMTeamTable]>, team_id: &str) -> Value {
    get_team_from_list(teams, team_id).map_or(Value::Null, |team| {
        json!(team.fields.base.team_alias.clone())
    })
}

async fn password_outcome(data: &BTreeMap<String, JsonData>, prevalidated: bool) -> Value {
    let policy = password_policy::Settings::default();
    let hasher = FixedHasher;
    let no_breach: Option<BreachChecker> = None;
    let deps = PasswordDeps {
        policy: &policy,
        hashing: &hasher,
        breach: &no_breach,
    };
    let mut prepared = data.clone();
    match hash_password_in_dict(&deps, &mut prepared, prevalidated).await {
        Ok(()) => json!({"ok": true, "data": prepared}),
        Err(
            PasswordFieldError::Check(_)
            | PasswordFieldError::NotText
            | PasswordFieldError::Hash(_),
        ) => json!({"ok": false}),
    }
}

fn new_user_outcome(
    data: &BTreeMap<String, JsonData>,
    user_role: Option<UserRole>,
    defaults: Option<&BTreeMap<String, JsonData>>,
    max_budget: Option<&Number>,
    budget_duration: Option<&str>,
) -> Value {
    let settings = Settings {
        max_internal_user_budget: max_budget.cloned(),
        internal_user_budget_duration: budget_duration.map(str::to_owned),
    };
    let values = defaults
        .into_iter()
        .flat_map(|entries| {
            entries
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
        })
        .collect();
    let params = DefaultUserParams { values };
    let mut prepared = data.clone();
    let generated = matches!(prepared.get("user_id"), Some(JsonData::Null));
    update_new_user_params(&settings, Some(&params), &mut prepared, user_role);
    if generated {
        prepared.insert(
            "user_id".to_owned(),
            JsonData::String("<generated>".to_owned()),
        );
    }
    json!({"data": prepared})
}

async fn duplicate_outcome(
    field: DuplicateKind,
    value: Option<&str>,
    stored: Option<&str>,
    connected: bool,
) -> Value {
    let duplicate_field = match field {
        DuplicateKind::Email => DuplicateField::Email,
        DuplicateKind::Id => DuplicateField::Id,
    };
    let recorded = connected.then(|| RecordedDuplicates {
        stored: stored.map(str::to_owned),
        queries: Mutex::new(Vec::new()),
    });
    let outcome = match recorded.as_ref() {
        Some(duplicates) => {
            check_duplicate_user_field(Some(duplicates), duplicate_field, value).await
        }
        None => check_duplicate_user_field(None, duplicate_field, value).await,
    };
    let query = recorded.as_ref().map_or(Value::Null, |duplicates| {
        recorded_query(&duplicates.queries)
    });
    match outcome {
        Ok(()) => json!({"ok": true, "where": query}),
        Err(DuplicateError::Conflict(conflict)) => json!({
            "status": DuplicateConflict::STATUS,
            "detail": {"error": conflict.to_string()},
            "where": query,
        }),
        Err(DuplicateError::DatabaseNotConnected) => {
            json!({"exception": "Database not connected", "where": query})
        }
        Err(DuplicateError::Lookup(error)) => {
            json!({"exception": error.to_string(), "where": query})
        }
    }
}

async fn team_add_outcome(
    user_id: &str,
    caller_id: &str,
    team_id: &str,
    failure: FailureKind,
) -> HelperResult {
    let mut fields = BTreeMap::new();
    fields.insert("user_id".to_owned(), JsonData::String(caller_id.to_owned()));
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).or_value_error()?;
    let adder = ScriptedTeamAdder {
        failure,
        request: Mutex::new(None),
    };
    let raised = add_user_to_team(&adder, user_id, team_id, &caller)
        .await
        .is_err();
    let request = adder
        .request
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    Ok(json!({"request": request, "raised": raised}))
}

async fn fetch_teams_outcome(user_id: &str, teams: Option<&Vec<String>>) -> HelperResult {
    let lookup = ScriptedTeams {
        teams: teams.cloned(),
    };
    let found = fetch_user_team_ids(&lookup, user_id)
        .await
        .or_value_error()?;
    Ok(json!(found))
}
