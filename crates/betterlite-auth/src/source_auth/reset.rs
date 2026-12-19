use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::{
    AutoRotateFlag, DefaultFilledList, Payload, PydanticBool, ZeroRotationCount,
};
use rust_decimal::Decimal;

use crate::resolved_key::view::VerificationTokenView;

// Neither token nor view implements Default, and the trusted source constructor must be infallible.
pub(super) fn clear_view(view: &mut VerificationTokenView) {
    clear_token(&mut view.token);
    clear_team(view);
    view.soft_budget = None;
    view.end_user_id = None;
    view.end_user_tpm_limit = None;
    view.end_user_rpm_limit = None;
    view.end_user_tpd_limit = None;
    view.end_user_max_budget = None;
    view.end_user_model_max_budget = None;
    view.organization_alias = None;
    view.organization_max_budget = None;
    view.organization_tpm_limit = None;
    view.organization_rpm_limit = None;
    view.organization_metadata = None;
    view.project_alias = None;
    view.project_metadata = None;
    view.last_refreshed_at = None;
}

fn clear_team(view: &mut VerificationTokenView) {
    view.team_spend = None;
    view.team_alias = None;
    view.team_tpm_limit = None;
    view.team_rpm_limit = None;
    view.team_tpd_limit = None;
    view.team_max_budget = None;
    view.team_soft_budget = None;
    view.team_model_max_budget = None;
    view.team_models.clear();
    view.team_blocked = false;
    view.team_model_aliases = None;
    view.team_member = None;
    view.team_metadata = None;
    view.team_object_permission_id = None;
    view.team_member_spend = None;
    view.team_member_tpm_limit = None;
    view.team_member_rpm_limit = None;
}

fn clear_token(token: &mut LiteLLMVerificationToken) {
    clear_token_policy(token);
    // scoped_source_auth replaces user_id, team_id and org_id immediately after this reset.
    for field in [
        &mut token.key_name,
        &mut token.key_alias,
        &mut token.agent_id,
        &mut token.project_id,
        &mut token.created_by,
        &mut token.updated_by,
        &mut token.object_permission_id,
        &mut token.rotation_interval,
    ] {
        *field = None;
    }
    token.token = None;
    token.created_at = None;
    token.updated_at = None;
    token.settings_updated_at = None;
    token.last_active = None;
    token.object_permission = None;
    token.access_group_ids = None;
    token.rotation_count = ZeroRotationCount::default();
    token.auto_rotate = AutoRotateFlag::default();
    token.last_rotation_at = None;
    token.key_rotation_at = None;
}

fn clear_token_policy(token: &mut LiteLLMVerificationToken) {
    token.spend = Decimal::ZERO;
    token.total_spend = Decimal::ZERO;
    token.max_budget = None;
    token.expires = None;
    token.models.clear();
    token.aliases = Payload::default();
    token.config = Payload::default();
    token.max_parallel_requests = None;
    token.metadata = Payload::default();
    token.tpm_limit = None;
    token.rpm_limit = None;
    token.tpd_limit = None;
    token.budget_duration = None;
    token.budget_reset_at = None;
    token.allowed_cache_controls = DefaultFilledList::default();
    token.allowed_routes = DefaultFilledList::default();
    token.key_type = None;
    token.permissions = Payload::default();
    token.model_spend = Payload::default();
    token.model_max_budget = Payload::default();
    token.budget_fallbacks.clear();
    token.soft_budget_cooldown = PydanticBool::default();
    token.blocked = None;
    token.litellm_budget_table = None;
    token.budget_id = None;
    token.router_settings = None;
    token.budget_limits = None;
}
