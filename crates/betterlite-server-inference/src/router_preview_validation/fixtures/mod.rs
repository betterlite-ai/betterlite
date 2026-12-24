use super::catalog::{AutoRouterCatalogEntry, build_auto_router_catalog};
use super::{calls::authorize_calls, error::PreviewError};
use async_trait::async_trait;
use betterlite_auth::auth_key_budgets::{Admission, money::Money};
use betterlite_auth::entity_model_access::resolved::ResolvedDeps;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_db::team_rows::{member::MemberRole, team::LiteLLMTeamTable};
use betterlite_db::{team_repository::decoder::TeamRecordError, team_rows::decoder::TeamRowError};
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::member_router_writes::error::MemberRouterError;
use betterlite_server_management::member_router_writes::fixtures::wiring::{
    NoDurations, NoSpend, model_context,
};
use betterlite_server_management::member_router_writes::fixtures::{
    TeamSpec, team, wiring::keyless_cipher,
};
use betterlite_server_management::model_write_fields::teams::TeamRows;
use chrono::DateTime;
use rust_decimal::Decimal;
use std::{collections::BTreeMap, future::pending};

pub struct Teams;
#[async_trait]
impl TeamRows for Teams {
    async fn find_team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, TeamQueryError> {
        match team_id {
            "pending" => pending().await,
            "missing" => Ok(None),
            _ => {
                let permission = ["/auto_router/manage"];
                let spec = TeamSpec {
                    team_id,
                    members: &["me", "other"],
                    blocked: team_id == "blocked",
                    permissions: (team_id != "closed").then_some(&permission),
                    aliases: &[],
                    models: &[],
                    organization_id: None,
                };
                let mut row = team(&spec).map_err(|source| TeamRecordError::Record {
                    source: TeamRowError::Json(source),
                })?;
                if team_id == "admin"
                    && let Some(member) = row.fields.base.members_with_roles.first_mut()
                {
                    member.role = MemberRole::Admin;
                }
                Ok(Some(row))
            }
        }
    }
}

pub async fn call(text: &str, spend: u32, throttle: bool) -> Result<(), PreviewError> {
    let config: JsonObject = serde_json::from_str(text)?;
    let key = r#"{"models":["allowed"],"max_budget":1,"tpm_limit":10,
                   "metadata":{"throttle_on_budget_exceeded":true}}"#;
    let mut auth = UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(key)?))
        .map_err(MemberRouterError::Caller)?;
    let aliases = BTreeMap::new();
    let models = model_context(&aliases);
    let deps = ResolvedDeps {
        teams: None,
        projects: None,
        admission: None,
        now: 0.0,
    };
    let budget = Admission {
        reader: &NoSpend {
            spend: Decimal::from(spend),
        },
        alerts: None,
        durations: &NoDurations,
        global_alert_emails: None,
        alert_fraction: Money::Finite(Decimal::ZERO),
        throttle_pct: throttle.then_some(0.5_f64),
        now: DateTime::UNIX_EPOCH,
        user_email: None,
    };
    authorize_calls(&config, &mut auth, &models, &deps, &budget).await
}

pub fn catalog(config: &str) -> Result<Option<Vec<AutoRouterCatalogEntry>>, serde_json::Error> {
    let settings: JsonData = serde_json::from_str(config)?;
    let raw = serde_json::to_string(&settings)?;
    let data = format!(
        r#"{{"model_id":"saved","model_name":"route","created_by":"me","model_info":{{"team_id":"t"}},"litellm_params":{{"model":"auto_router/complexity_router","complexity_router_config":{raw}}}}}"#
    );
    let row = serde_json::from_str(&data)?;
    Ok(build_auto_router_catalog(&[row], &keyless_cipher()))
}
