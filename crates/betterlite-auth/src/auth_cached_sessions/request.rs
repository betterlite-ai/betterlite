use chrono::{DateTime, FixedOffset};
use secrecy::SecretString;

use crate::auth_model_budgets::end_user::EndUserParams;
use crate::resolved_key::auth::{ParentOtelSpan, UserAPIKeyAuth};

use super::ports::{CachedTokenSource, EndUserIdSource, EndUserSource, IdentityPrefetcher};

pub struct CachedSessionRequest<'req> {
    pub api_key: &'req SecretString,
    pub resolved_token: Option<&'req UserAPIKeyAuth>,
    pub raw_end_user_id: Option<&'req str>,
    pub parent_otel_span: Option<&'req ParentOtelSpan>,
    pub now: DateTime<FixedOffset>,
}

pub struct CachedSessionDependencies<'deps> {
    pub end_user_ids: &'deps dyn EndUserIdSource,
    pub prefetch: &'deps dyn IdentityPrefetcher,
    pub end_users: &'deps dyn EndUserSource,
    pub tokens: &'deps dyn CachedTokenSource,
    pub has_database: bool,
    pub ui_login: Option<bool>,
    pub max_end_user_budget_id: Option<&'deps str>,
    pub minimum_custom_key_length: i64,
    pub master_key: Option<&'deps SecretString>,
}

#[derive(Debug)]
pub struct CachedSessionOutcome {
    pub token: Option<UserAPIKeyAuth>,
    pub end_user_params: EndUserParams,
    pub is_master_key_valid: bool,
}
