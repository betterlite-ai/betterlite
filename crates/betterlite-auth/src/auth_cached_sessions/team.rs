use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;

use crate::resolved_key::auth::UserAPIKeyAuth;

use super::request::CachedSessionDependencies;

pub(super) async fn refresh(deps: &CachedSessionDependencies<'_>, token: &mut UserAPIKeyAuth) {
    let Some(team_id) = token.view.token.team_id.as_deref() else {
        return;
    };
    if team_id == UI_TEAM_ID {
        return;
    }
    let team = match deps.tokens.cached_team(team_id).await {
        Ok(team) => team,
        Err(error) => {
            tracing::debug!(error = %error, "the cached team could not be read");
            return;
        }
    };
    if !is_newer(&team, token) {
        return;
    }
    apply(&team, token);
}

// the source compares two pydantic floats with strictly greater, and only when both joint views
// carry a timestamp; the token's decimal text is read back as the same f64 Python parsed
fn is_newer(team: &LiteLLMTeamTableCachedObj, token: &UserAPIKeyAuth) -> bool {
    let (Some(team_refreshed), Some(token_refreshed)) =
        (team.last_refreshed_at, token.view.last_refreshed_at)
    else {
        return false;
    };
    token_refreshed
        .to_string()
        .parse::<f64>()
        .is_ok_and(|token_time| team_refreshed > token_time)
}

// every team_{k} field the token declares that the team row has, nulls included; the loop names the
// target team_ plus the row key, so a row's team_alias would aim at a nonexistent team_team_alias and
// the token keeps its stale alias
fn apply(team: &LiteLLMTeamTableCachedObj, token: &mut UserAPIKeyAuth) {
    let fields = &team.team.fields;
    token.view.team_spend = fields.spend;
    token.view.team_tpm_limit = fields.base.tpm_limit;
    token.view.team_rpm_limit = fields.base.rpm_limit;
    token.view.team_tpd_limit = fields.base.tpd_limit;
    token.view.team_max_budget = fields.base.max_budget;
    token.view.team_soft_budget = fields.base.soft_budget;
    token.view.team_models = fields
        .base
        .models
        .iter()
        .cloned()
        .map(JsonData::String)
        .collect();
    token.view.team_blocked = fields.base.blocked;
    token.view.team_model_max_budget = fields.model_max_budget.0.clone().map(Payload);
    token.view.team_metadata = fields.base.metadata.clone().map(Payload);
    token
        .view
        .team_object_permission_id
        .clone_from(&fields.object_permission_id);
    token
        .extra
        .team_object_permission
        .clone_from(&fields.object_permission);
}
