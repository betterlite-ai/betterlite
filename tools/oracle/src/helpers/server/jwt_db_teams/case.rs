use std::collections::BTreeMap;

use betterlite_auth::jwt_db_teams::settings::DbTeamSettings;
use betterlite_auth::pass_through_registry::{
    PassThroughMetadata, PassThroughRegistry, PassThroughRouteType,
};
use betterlite_config::sections::jwt_settings::groups::{RouteFields, TeamFields};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Function {
    AdminHeader,
    DbTeams,
    HeaderMembership,
    RouteAllowed,
    SingleTeam,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    pub(super) scenarios: Vec<Scenario>,
}

// one fallback call: the stored rows, the request facts and the two upsert sources
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Scenario {
    pub(super) function: Function,
    #[serde(default)]
    pub(super) fields: Fields,
    #[serde(default)]
    pub(super) teams: BTreeMap<String, JsonData>,
    // member rows keyed "user_id:team_id", as the membership read returns them
    #[serde(default)]
    pub(super) memberships: BTreeMap<String, LiteLLMTeamMembership>,
    // rows the scripted upsert creates, keyed by the id it was asked for
    #[serde(default)]
    pub(super) provisioned: BTreeMap<String, LiteLLMTeamTable>,
    #[serde(default)]
    pub(super) route: String,
    #[serde(default)]
    pub(super) route_method: Option<String>,
    #[serde(default)]
    pub(super) registered_route: Option<bool>,
    #[serde(default)]
    pub(super) headers: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) user_id: Option<String>,
    #[serde(default)]
    pub(super) user_teams: Vec<String>,
    #[serde(default)]
    pub(super) requested_model: Option<String>,
    #[serde(default, rename = "enforce_team_based_model_access")]
    pub(super) enforce_model_access: Option<bool>,
    #[serde(default)]
    pub(super) team_id: Option<String>,
    #[serde(default)]
    pub(super) header_value: Option<String>,
    // the explicit team_id_upsert argument; absent reads the handler setting
    #[serde(default)]
    pub(super) upsert_argument: Option<bool>,
    #[serde(default)]
    pub(super) database: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Fields {
    pub(super) team_id_upsert: Option<bool>,
    // absent keeps the pinned default list, as LiteLLM_JWTAuth's own default does
    pub(super) team_allowed_routes: Option<Vec<String>>,
}

pub(super) fn settings(fields: &Fields) -> DbTeamSettings {
    let team_allowed_routes = fields
        .team_allowed_routes
        .clone()
        .unwrap_or_else(|| RouteFields::default().team_allowed_routes);
    DbTeamSettings::from_fields(
        &TeamFields {
            team_id_jwt_field: None,
            team_id_upsert: fields.team_id_upsert.unwrap_or(false),
            team_ids_jwt_field: None,
            upsert_sso_user_to_team: false,
            team_id_default: None,
            team_alias_jwt_field: None,
        },
        &RouteFields {
            admin_jwt_scope: String::new(),
            admin_allowed_routes: Vec::new(),
            team_allowed_routes,
            public_allowed_routes: Vec::new(),
        },
    )
}

// the case sets one protected route; the fake registry LiteLLM reads accepts the same route and method
pub(super) fn registry(scenario: &Scenario) -> PassThroughRegistry {
    if !scenario.registered_route.unwrap_or(false) {
        return PassThroughRegistry {
            root_path: String::new(),
            registrations: Vec::new(),
        };
    }
    let method = scenario
        .route_method
        .as_deref()
        .unwrap_or_default()
        .to_uppercase();
    PassThroughRegistry {
        root_path: String::new(),
        registrations: vec![(
            format!("p1:exact:{}:{method}", scenario.route),
            PassThroughMetadata {
                endpoint_id: "p1".to_owned(),
                route_type: PassThroughRouteType::Exact,
                path: scenario.route.clone(),
                methods: vec![method],
                auth: Some(true),
            },
        )],
    }
}
