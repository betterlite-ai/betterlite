use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::jwt_db_teams::ResolvedTeam;
use betterlite_auth::jwt_db_teams::admin::attach_team_from_header_for_admin;
use betterlite_auth::jwt_db_teams::db_fallback::{
    DbFallbackContext, DbFallbackRequest, resolve_db_team_fallback,
};
use betterlite_auth::jwt_db_teams::membership::validate_header_team_in_db_membership;
use betterlite_auth::jwt_db_teams::route::is_team_route_allowed;
use betterlite_auth::jwt_db_teams::settings::DbTeamSettings;
use betterlite_auth::jwt_db_teams::single::resolve_single_team_fallback;
use betterlite_auth::membership_load::MembershipLookup;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use serde_json::{Value, json};
use tokio::runtime::Builder;

mod case;
mod script;

use self::case::{Function, Input, Scenario, registry, settings};
use self::script::Script;

static UNRESOLVED_PROVIDER: UnresolvedProviderInference = UnresolvedProviderInference;

pub(crate) struct Op;

// the five JWT DB-team helpers, each answering with the values and events of one scripted call
impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        let answers = input
            .scenarios
            .iter()
            .map(|scenario| runtime.block_on(answer(scenario)))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(json!({"scenarios": answers}))
    }
}

async fn answer(scenario: &Scenario) -> HelperResult {
    let script = Arc::new(Script::new(scenario));
    let database = scenario.database.unwrap_or(true);
    let lookup = script::lookup(&script, database);
    let memberships = script::membership_lookup(&script, database);
    let settings = settings(&scenario.fields);
    let result = match scenario.function {
        Function::AdminHeader => Ok(admin_value(scenario, &lookup, &settings).await),
        Function::SingleTeam => single_value(scenario, &lookup, &memberships).await,
        Function::DbTeams => db_value(scenario, &lookup, &memberships, &settings).await,
        Function::RouteAllowed => Ok(route_value(scenario, &settings)),
        Function::HeaderMembership => header_value(scenario),
    };
    Ok(tagged(result, &script))
}

async fn admin_value(scenario: &Scenario, lookup: &TeamLookup, settings: &DbTeamSettings) -> Value {
    let attached = attach_team_from_header_for_admin(
        &scenario.route,
        Some(&scenario.headers),
        scenario.upsert_argument,
        lookup,
        settings,
    )
    .await;
    match attached {
        Some(team) => json!({
            "team_id": team.team_id,
            "team_object_id": team.team.fields.base.team_id,
        }),
        None => json!({"team_id": Value::Null, "team_object_id": Value::Null}),
    }
}

async fn single_value(
    scenario: &Scenario,
    lookup: &TeamLookup,
    memberships: &MembershipLookup,
) -> Result<Value, ProxyException> {
    resolve_single_team_fallback(
        &scenario.user_teams,
        scenario.user_id.as_deref(),
        scenario.upsert_argument,
        lookup,
        memberships,
    )
    .await
    .map(resolved_value)
    .map_err(|error| error.into_proxy_exception())
}

async fn db_value(
    scenario: &Scenario,
    lookup: &TeamLookup,
    memberships: &MembershipLookup,
    settings: &DbTeamSettings,
) -> Result<Value, ProxyException> {
    let routes = registry(scenario);
    let aliases = BTreeMap::new();
    let models = ModelAccessContext {
        view: None,
        global_model_aliases: &aliases,
        compaction: None,
        provider: &UNRESOLVED_PROVIDER,
        max_recurse_depth: 100,
    };
    let request = DbFallbackRequest {
        user_teams: &scenario.user_teams,
        user_id: scenario.user_id.as_deref(),
        requested_model: scenario.requested_model.as_deref(),
        route: &scenario.route,
        request_method: scenario.route_method.as_deref(),
        team_id_upsert: scenario.upsert_argument.unwrap_or(false),
        enforce_team_based_model_access: scenario.enforce_team_based_model_access.unwrap_or(false),
    };
    let deps = DbFallbackContext {
        lookup,
        memberships,
        models: &models,
        registry: &routes,
        settings,
    };
    resolve_db_team_fallback(&request, &deps)
        .await
        .map(resolved_value)
        .map_err(|error| error.into_proxy_exception())
}

fn route_value(scenario: &Scenario, settings: &DbTeamSettings) -> Value {
    let routes = registry(scenario);
    let allowed = is_team_route_allowed(
        &scenario.route,
        scenario.route_method.as_deref(),
        &routes,
        settings,
    );
    json!({"allowed": allowed})
}

fn header_value(scenario: &Scenario) -> Result<Value, ProxyException> {
    let team_id = scenario.team_id.as_deref().unwrap_or_default();
    let header_value = scenario.header_value.as_deref().unwrap_or_default();
    validate_header_team_in_db_membership(team_id, &scenario.user_teams, header_value)
        .map(|()| json!({"ok": true}))
        .map_err(|error| error.into_proxy_exception())
}

// the three values every fallback returns, with absent team and member rows as null
fn resolved_value(resolved: ResolvedTeam) -> Value {
    json!({
        "team_id": resolved.team_id,
        "team_object_id": resolved.team.map(|team| team.fields.base.team_id),
        "membership_user_id": resolved.membership.as_ref().map(|row| row.user_id.clone()),
        "membership_team_id": resolved.membership.as_ref().map(|row| row.team_id.clone()),
    })
}

fn tagged(result: Result<Value, ProxyException>, script: &Arc<Script>) -> Value {
    let events = json!(script.events());
    match result {
        Ok(value) => json!({"events": events, "value": value}),
        Err(exception) => json!({"error": error_fields(exception), "events": events}),
    }
}

fn error_fields(exception: ProxyException) -> Value {
    json!({
        "status": exception.code.parse::<u16>().unwrap_or_default(),
        "message": exception.message,
        "type": exception.error_type,
        "param": exception.param.unwrap_or_else(|| "None".to_owned()),
        "code": exception.code,
    })
}
