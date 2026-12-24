use betterlite_auth::management_routes::key_routes::KeyManagementRoute;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::json_body::{BodyError, decode_body};
use betterlite_server_base::router_dependencies::config_write::validate_config_write;
use betterlite_server_base::router_dependencies::error::ComplexityConfigWriteError;
use betterlite_server_base::router_dependencies::predicates::replaces_tiers_or_prompt;
use betterlite_server_base::team_access::access::is_team_admin;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::roster::member_has_permission;
use betterlite_server_management::member_router_writes::body::text;
use betterlite_server_management::member_router_writes::error::MemberRouterError;
use betterlite_server_management::model_write_fields::teams::TeamRows;
use serde::{
    Deserialize, Serialize,
    de::{DeserializeOwned, IgnoredAny},
};

use self::catalog::AutoRouterCatalogEntry;
use self::error::PreviewError;

pub mod calls;
pub mod catalog;
pub mod error;
#[cfg(any(test, feature = "testing"))]
#[path = "router_preview_validation/fixtures/mod.rs"]
pub mod fixtures;
mod tests;
mod tuning;

pub const MAX_BYTES: usize = 0x0010_0000;
#[derive(Debug, Deserialize)]
pub struct Request {
    pub team_id: Option<String>,
    pub saved_model_id: Option<String>,
    pub complexity_router_config: Option<JsonObject>,
}

pub fn parse<T>(bytes: &[u8]) -> Result<T, PreviewError>
where
    T: DeserializeOwned,
{
    if bytes.len() > MAX_BYTES {
        return Err(PreviewError::TooLarge);
    }
    match bytes.trim_ascii() {
        // The shared decoder would treat an explicit null as an absent body.
        b"null" => {}
        // Check syntax without letting serde populate struct fields positionally.
        [b'[', ..] => {
            decode_body::<IgnoredAny>(bytes)?;
        }
        _ => return Ok(decode_body(bytes)?),
    }
    Err(PreviewError::Body(BodyError::value_error(
        &["body"],
        "Input should be an object".to_owned(),
    )))
}

#[derive(Debug)]
pub enum Access {
    Proxy,
    TeamAdmin,
    Member(Box<LiteLLMTeamTable>),
}

pub async fn authorize(
    caller: &TeamCaller,
    team_id: Option<&str>,
    teams: Option<&dyn TeamRows>,
) -> Result<Access, PreviewError> {
    if caller.user_role == Some(UserRole::ProxyAdmin) {
        return Ok(Access::Proxy);
    }
    let id = team_id.ok_or(PreviewError::TeamRequired(caller.user_role))?;
    let team = teams
        .ok_or(PreviewError::Database)?
        .find_team(id)
        .await
        .map_err(Box::new)?
        .ok_or_else(|| PreviewError::UnknownTeam(id.to_owned()))?;
    let base = &team.fields.base;
    if is_team_admin(caller, base) {
        return Ok(Access::TeamAdmin);
    }
    let role = matches!(
        caller.user_role,
        Some(UserRole::InternalUser | UserRole::Team | UserRole::OrgAdmin)
    );
    let foreign = caller
        .team_id
        .as_deref()
        .is_some_and(|key| key != UI_TEAM_ID && key != id);
    if !role
        || foreign
        || base.blocked
        || !member_has_permission(caller, base, KeyManagementRoute::AutoRouterManage.value())
    {
        return Err(PreviewError::Member(MemberRouterError::TeamDenied));
    }
    Ok(Access::Member(Box::new(team)))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    pub valid: bool,
    pub error: Option<String>,
}

#[must_use]
pub fn validate(config: JsonObject) -> Verdict {
    let error = validate_config_write(Some(&Json::Object(config)))
        .err()
        .map(|error| {
            let message = error.to_string();
            if matches!(error, ComplexityConfigWriteError::Invalid { .. }) {
                message.replacen(": ", ": Value error, ", 1)
            } else {
                message
            }
        });
    Verdict {
        valid: error.is_none(),
        error,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Feature {
    HeuristicV2,
    Capability,
    LlmV2,
    TierOrClassifierPrompt,
    HeuristicTuning,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Allowance {
    pub key: Feature,
    pub limit: Option<usize>,
    pub remaining: Option<usize>,
    pub available: bool,
    pub used_by_this_router: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Availability {
    pub allowances: [Allowance; 5],
    pub error: Option<String>,
}

const FEATURES: [Feature; 5] = [
    Feature::HeuristicV2,
    Feature::Capability,
    Feature::LlmV2,
    Feature::TierOrClassifierPrompt,
    Feature::HeuristicTuning,
];

pub fn availability(
    caller: &TeamCaller,
    access: &Access,
    request: &Request,
    rows: Option<&[AutoRouterCatalogEntry]>,
    baseline: Option<&JsonData>,
) -> Result<Availability, PreviewError> {
    let catalog = rows.ok_or(PreviewError::Unavailable)?;
    let mut owned = None;
    let mut tuned = false;
    if let Some(id) = &request.saved_model_id {
        let saved = catalog
            .iter()
            .find(|row| row.model_id == *id)
            .ok_or(PreviewError::Missing)?;
        if !matches!(access, Access::Proxy)
            && (saved.team_id != request.team_id
                || (matches!(access, Access::Member(_)) && saved.created_by != caller.user_id))
        {
            return Err(PreviewError::Foreign);
        }
        let raw = &saved.deployment.litellm_params.complexity_router_config;
        let config: Json = serde_json::from_value(serde_json::to_value(raw)?)?;
        tuned = tuning::changed(&config, id, baseline);
        if let Json::Object(fields) = config {
            owned = match text(fields.get("classifier_type")) {
                Some("heuristic_v2") => Some(Feature::HeuristicV2),
                Some("capability") => Some(Feature::Capability),
                Some("llm_v2") => Some(Feature::LlmV2),
                _ => replaces_tiers_or_prompt(Some(&fields))
                    .then_some(Feature::TierOrClassifierPrompt),
            };
        }
    }
    let tuning = tuned.then_some(Feature::HeuristicTuning);
    let allowances = FEATURES.map(|key| Allowance {
        key,
        limit: None,
        remaining: None,
        available: true,
        used_by_this_router: [owned, tuning].contains(&Some(key)),
    });
    Ok(Availability {
        allowances,
        error: None,
    })
}
