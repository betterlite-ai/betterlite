use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::OptionalPayload;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_logging::logging_success::ports::SuccessClock;
use chrono::{DateTime, FixedOffset};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};

use crate::auth_identity::roles::{get_user_role, is_user_proxy_admin};
use crate::resolved_key::auth::{AuthError, AuthInput, ParentOtelSpan, UserAPIKeyAuth};
use crate::user_roles::UserRole;

use super::service::{AuthServiceEvent, AuthServiceSink};

// _return_user_api_key_auth_obj's arguments: the row the request already holds and the token's own dict.
pub struct AssembleInput<'request> {
    pub user: Option<&'request LiteLLMUserTable>,
    pub api_key: &'request SecretString,
    pub parent_otel_span: Option<ParentOtelSpan>,
    pub valid_token_dict: BTreeMap<String, JsonData>,
    pub route: &'request str,
    pub start_time: DateTime<FixedOffset>,
    pub explicit_role: Option<UserRole>,
}

pub fn assemble(
    input: AssembleInput<'_>,
    clock: &dyn SuccessClock,
    sink: &dyn AuthServiceSink,
) -> Result<UserAPIKeyAuth, AuthError> {
    // the success hook is scheduled before the key object is validated, so a rejection still reports it
    sink.emit(&AuthServiceEvent::until_now(
        input.route,
        input.start_time,
        input.parent_otel_span.clone(),
        clock,
    ));
    let token_defines_span = input.valid_token_dict.contains_key("parent_otel_span");
    let mut fields = base_fields(&input);
    fields.extend(input.valid_token_dict);
    if let Some(user) = input.user {
        fields.extend(user_fields(user)?);
    }
    if is_user_proxy_admin(input.user) {
        fields.insert(
            "user_role".to_owned(),
            JsonData::String(UserRole::ProxyAdmin.to_string()),
        );
    }
    let mut key = UserAPIKeyAuth::construct(AuthInput::Dict(fields))?;
    if !token_defines_span && matches!(input.parent_otel_span, Some(ParentOtelSpan::Opaque)) {
        key.extra.parent_otel_span = Some(ParentOtelSpan::Opaque);
    }
    Ok(key)
}

fn base_fields(input: &AssembleInput<'_>) -> BTreeMap<String, JsonData> {
    let role = input
        .explicit_role
        .or_else(|| get_user_role(input.user))
        .unwrap_or(UserRole::InternalUser);
    let mut fields = BTreeMap::new();
    fields.insert(
        "api_key".to_owned(),
        JsonData::String(input.api_key.expose_secret().to_owned()),
    );
    fields.insert("user_role".to_owned(), JsonData::String(role.to_string()));
    if let Some(ParentOtelSpan::Json(value)) = &input.parent_otel_span {
        fields.insert("parent_otel_span".to_owned(), value.clone());
    }
    fields
}

// the six row fields are always assigned, so a null row value clears what the token dict carried
#[derive(serde::Serialize)]
struct UserFields<'user> {
    #[serde(rename = "user_tpm_limit")]
    tpm_limit: Option<i64>,
    #[serde(rename = "user_rpm_limit")]
    rpm_limit: Option<i64>,
    #[serde(rename = "user_email")]
    email: Option<&'user str>,
    #[serde(
        rename = "user_spend",
        with = "rust_decimal::serde::arbitrary_precision"
    )]
    spend: Decimal,
    #[serde(
        rename = "user_max_budget",
        with = "rust_decimal::serde::arbitrary_precision_option"
    )]
    max_budget: Option<Decimal>,
    #[serde(rename = "user_model_max_budget")]
    model_max_budget: &'user OptionalPayload,
}

fn user_fields(user: &LiteLLMUserTable) -> Result<BTreeMap<String, JsonData>, AuthError> {
    let text = serde_json::to_string(&UserFields {
        tpm_limit: user.tpm_limit,
        rpm_limit: user.rpm_limit,
        email: user.user_email.as_deref(),
        spend: user.spend,
        max_budget: user.max_budget,
        model_max_budget: &user.model_max_budget,
    })
    .map_err(AuthError::Json)?;
    serde_json::from_str(&text).map_err(AuthError::Json)
}
