use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::end_user::Region;
use serde::Serialize;

use crate::resolved_key::auth::UserAPIKeyAuth;

// The fields B889 merges or enriches that a caller can observe, as native types.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct TokenView {
    pub api_key_present: bool,
    pub user_role: Option<String>,
    pub user_email: Option<String>,
    pub user_tpm_limit: Option<i64>,
    pub user_rpm_limit: Option<i64>,
    pub user_spend: Option<String>,
    pub user_max_budget: Option<String>,
    pub user_model_max_budget: Option<Payload>,
    pub end_user_id: Option<String>,
    pub end_user_tpm_limit: Option<i64>,
    pub end_user_rpm_limit: Option<i64>,
    pub end_user_tpd_limit: Option<i64>,
    pub end_user_max_budget: Option<String>,
    pub end_user_model_max_budget: Option<Payload>,
    pub allowed_model_region: Option<Region>,
}

#[must_use]
pub fn token_view(token: &UserAPIKeyAuth) -> TokenView {
    TokenView {
        api_key_present: token.extra.api_key.0.is_some(),
        user_role: token.extra.user_role.map(|role| role.to_string()),
        user_email: token.extra.user_email.clone(),
        user_tpm_limit: token.extra.user_tpm_limit,
        user_rpm_limit: token.extra.user_rpm_limit,
        user_spend: token
            .extra
            .user_spend
            .map(|value| value.normalize().to_string()),
        user_max_budget: token
            .extra
            .user_max_budget
            .map(|value| value.normalize().to_string()),
        user_model_max_budget: token.extra.user_model_max_budget.clone(),
        end_user_id: token.view.end_user_id.clone(),
        end_user_tpm_limit: token.view.end_user_tpm_limit,
        end_user_rpm_limit: token.view.end_user_rpm_limit,
        end_user_tpd_limit: token.view.end_user_tpd_limit,
        end_user_max_budget: token
            .view
            .end_user_max_budget
            .map(|value| value.normalize().to_string()),
        end_user_model_max_budget: token.view.end_user_model_max_budget.clone(),
        allowed_model_region: token.extra.allowed_model_region.clone(),
    }
}
