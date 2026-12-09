use std::collections::BTreeMap;

use betterlite_analytics::canonical_date::ScopeDenied;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::daily_activity_contracts::DailyActivityScopeInput;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_spend::daily_activity_entities::query::{
    AgentQueryParams, CustomerQueryParams, EntityQueryParams, OrganizationQueryParams,
    TagQueryParams,
};
use betterlite_server_spend::daily_activity_entities::testing::user_lookup;
use betterlite_server_spend::daily_activity_entities::{
    EntityScopeContext, EntityScopeError, entity_resolver, parse_entity_query, resolve_entity_scope,
};
use betterlite_server_spend::daily_activity_scopes::build::ResolvedScope;
use betterlite_server_spend::daily_activity_scopes::query::{
    EntityQuery, TeamQueryParams, UserQueryParams,
};
use betterlite_server_spend::daily_activity_scopes::resolvers::{Entity, EntityScopeResolver};
use serde::Deserialize;
use serde_json::json;
use tokio::runtime::Builder;

#[derive(Debug, Deserialize)]
#[serde(tag = "function", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Input {
    ParseUser {
        query: UserQueryParams,
    },
    ParseTeam {
        query: TeamQueryParams,
    },
    ParseTag {
        query: TagQueryParams,
    },
    ParseOrganization {
        query: OrganizationQueryParams,
    },
    ParseCustomer {
        query: CustomerQueryParams,
    },
    ParseAgent {
        query: AgentQueryParams,
    },
    DispatchTag {
        caller: Caller,
        query: TagQueryParams,
    },
    DispatchCustomer {
        caller: Caller,
        query: CustomerQueryParams,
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
            Input::ParseUser { query } => parse_value(EntityQueryParams::User(query.clone())),
            Input::ParseTeam { query } => parse_value(EntityQueryParams::Team(query.clone())),
            Input::ParseTag { query } => parse_value(EntityQueryParams::Tag(query.clone())),
            Input::ParseOrganization { query } => {
                parse_value(EntityQueryParams::Organization(query.clone()))
            }
            Input::ParseCustomer { query } => {
                parse_value(EntityQueryParams::Customer(query.clone()))
            }
            Input::ParseAgent { query } => parse_value(EntityQueryParams::Agent(query.clone())),
            Input::DispatchTag { caller, query } => {
                let parsed = parse_entity_query(EntityQueryParams::Tag(query.clone()));
                dispatch_value(caller, Entity::Tag, &parsed)
            }
            Input::DispatchCustomer { caller, query } => {
                let parsed = parse_entity_query(EntityQueryParams::Customer(query.clone()));
                dispatch_value(caller, Entity::Customer, &parsed)
            }
            Input::Resolvers => Ok(resolver_set()),
        }
    }
}

fn parse_value(params: EntityQueryParams) -> HelperResult {
    query_value(&parse_entity_query(params))
}

fn caller_key(caller: &Caller) -> Result<UserAPIKeyAuth, Box<HelperError>> {
    let pairs = [
        (
            "user_id",
            caller
                .user_id
                .as_ref()
                .map(|value| JsonData::String(value.clone())),
        ),
        (
            "user_role",
            caller
                .user_role
                .map(|role| JsonData::String(role.to_string())),
        ),
    ];
    let fields = pairs
        .into_iter()
        .filter_map(|(name, value)| value.map(|value| (String::from(name), value)))
        .collect();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).or_value_error()
}

// the helper has no database, so only the caller shapes that never reach one are replayable
fn dispatch_value(caller: &Caller, entity: Entity, query: &EntityQuery) -> HelperResult {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .or_value_error()?;
    let auth = caller_key(caller)?;
    let lookup = user_lookup().or_value_error()?;
    let context = EntityScopeContext {
        auth: &auth,
        lookup: &lookup,
        database: None,
    };
    match runtime.block_on(resolve_entity_scope(entity, &context, query)) {
        Ok(resolved) => resolution_value(&resolved),
        Err(EntityScopeError::Denied(denied)) => Ok(denial_value(&denied)),
        Err(error) => Err(error).or_value_error(),
    }
}

fn query_value(query: &EntityQuery) -> HelperResult {
    Ok(json!({
        "entity_ids": query.entity_ids,
        "exclude_entity_ids": query.exclude_entity_ids,
        "api_key": query.api_key_hash,
        "start_date": query.start_date,
        "end_date": query.end_date,
        "model": query.model,
        "timezone_offset_minutes": query.timezone_offset_minutes,
        "include_current_utc_day": query.include_current_utc_day,
    }))
}

fn resolution_value(resolved: &ResolvedScope) -> HelperResult {
    let input: &DailyActivityScopeInput = resolved.scope.as_ref();
    let scope = serde_json::to_value(input)?;
    Ok(json!({
        "scope": scope,
        "entity_metadata": resolved.entity_metadata,
    }))
}

fn denial_value(denied: &ScopeDenied) -> serde_json::Value {
    json!({
        "denied": {
            "status_code": denied.status.status_code(),
            "reason": denied.reason,
        },
    })
}

fn resolver_set() -> serde_json::Value {
    serde_json::Value::Array(
        [
            Entity::User,
            Entity::Team,
            Entity::Tag,
            Entity::Organization,
            Entity::Customer,
            Entity::Agent,
        ]
        .into_iter()
        .map(resolver_row)
        .collect(),
    )
}

fn resolver_row(entity: Entity) -> serde_json::Value {
    let resolver = entity_resolver(entity);
    json!([
        resolver.entity.name(),
        resolver.table.metadata().table_name,
        resolver.entity_id_field,
        resolver.route_prefixes,
        resolver.tags,
        resolver.include_entity_breakdown,
        operation_names_row(resolver),
    ])
}

fn operation_names_row(resolver: &EntityScopeResolver) -> serde_json::Value {
    json!([
        resolver.operation_names.aggregated,
        resolver.operation_names.search,
        resolver.operation_names.key_page,
        resolver.operation_names.model_top_keys,
        resolver.operation_names.export,
        resolver.operation_names.cache_leakage_keys,
    ])
}
