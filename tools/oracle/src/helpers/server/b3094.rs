use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::daily_activity_contracts::DailyActivityScopeInput;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_spend::daily_activity_scopes::build::{ResolvedScope, ScopesError};
use betterlite_server_spend::daily_activity_scopes::query::{
    EntityQuery, TeamQueryParams, UserQueryParams, team_entity_query, user_entity_query,
};
use betterlite_server_spend::daily_activity_scopes::resolvers::{
    EntityScopeResolver, TEAM_RESOLVER, USER_RESOLVER,
};
use betterlite_server_spend::daily_activity_scopes::user::resolve_user;
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Debug, Deserialize)]
#[serde(tag = "function", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Input {
    UserQuery {
        query: UserQueryParams,
    },
    TeamQuery {
        query: TeamQueryParams,
    },
    ResolveUser {
        caller: Caller,
        query: UserQueryParams,
    },
    Resolvers,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Caller {
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    user_role: Option<UserRole>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        match input {
            Input::UserQuery { query } => query_value(&user_entity_query(query.clone())),
            Input::TeamQuery { query } => query_value(&team_entity_query(query.clone())),
            Input::ResolveUser { caller, query } => resolve_value(caller, query),
            Input::Resolvers => Ok(json!({
                "user": resolver_value(&USER_RESOLVER),
                "team": resolver_value(&TEAM_RESOLVER),
            })),
        }
    }
}

fn caller_key(caller: &Caller) -> Result<UserAPIKeyAuth, Box<HelperError>> {
    let mut fields = BTreeMap::new();
    let user_id = caller.user_id.clone().map(JsonData::String);
    let role = caller
        .user_role
        .map(|role| JsonData::String(role.to_string()));
    fields.extend(user_id.map(|value| (String::from("user_id"), value)));
    fields.extend(role.map(|value| (String::from("user_role"), value)));
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).or_value_error()
}

#[derive(Serialize)]
struct QueryValue {
    entity_ids: Option<Vec<String>>,
    exclude_entity_ids: Vec<String>,
    #[serde(rename = "api_key")]
    api_key_hash: Option<String>,
    start_date: Option<String>,
    end_date: Option<String>,
    model: Option<String>,
    timezone_offset_minutes: Option<i64>,
    include_current_utc_day: bool,
}

fn query_value(query: &EntityQuery) -> HelperResult {
    serde_json::to_value(QueryValue {
        entity_ids: query.entity_ids.clone(),
        exclude_entity_ids: query.exclude_entity_ids.clone(),
        api_key_hash: query.api_key_hash.clone(),
        start_date: query.start_date.clone(),
        end_date: query.end_date.clone(),
        model: query.model.clone(),
        timezone_offset_minutes: query.timezone_offset_minutes,
        include_current_utc_day: query.include_current_utc_day,
    })
    .or_value_error()
}

fn resolve_value(caller: &Caller, query: &UserQueryParams) -> HelperResult {
    let auth = caller_key(caller)?;
    match resolve_user(&auth, &user_entity_query(query.clone())) {
        Ok(resolved) => resolution_value(&resolved),
        Err(ScopesError::Denied(denied)) => Ok(json!({
            "denied": {
                "status_code": denied.status.status_code(),
                "reason": denied.reason,
            }
        })),
        Err(ScopesError::Caller(error)) => Ok(json!({
            "raised": {
                "status_code": error.status_code().map(|status| status.as_u16()),
                "detail": {"error": error.to_string()},
            }
        })),
        Err(ScopesError::Team(error)) => Err(error).or_value_error(),
        Err(ScopesError::Scope(error)) => Err(error).or_value_error(),
    }
}

fn resolution_value(resolved: &ResolvedScope) -> HelperResult {
    let input: &DailyActivityScopeInput = resolved.scope.as_ref();
    let scope = serde_json::to_value(input)?;
    Ok(json!({
        "scope": scope,
        "entity_metadata": resolved.entity_metadata,
    }))
}

fn resolver_value(resolver: &EntityScopeResolver) -> serde_json::Value {
    let names = resolver.operation_names;
    json!({
        "entity": resolver.entity.name(),
        "table": resolver.table.metadata().table_name,
        "entity_id_field": resolver.entity_id_field,
        "route_prefixes": resolver.route_prefixes,
        "tags": resolver.tags,
        "include_entity_breakdown": resolver.include_entity_breakdown,
        "operation_names": {
            "aggregated": names.aggregated,
            "search": names.search,
            "key_page": names.key_page,
            "model_top_keys": names.model_top_keys,
            "export": names.export,
            "cache_leakage_keys": names.cache_leakage_keys,
        },
    })
}
