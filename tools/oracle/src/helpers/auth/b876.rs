use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_auth::auth_cached_sessions::ports::{
    CachedTokenSource, EndUserIdSource, EndUserSource, EndUserSourceError, IdentityPrefetcher,
};
use betterlite_auth::auth_cached_sessions::request::{
    CachedSessionDependencies, CachedSessionOutcome, CachedSessionRequest,
};
use betterlite_auth::auth_cached_sessions::session::cached_session;
use betterlite_auth::auth_end_users::object::{EndUserObjectError, EndUserRequest};
use betterlite_auth::auth_errors::conversion::{as_proxy_exception, other_message_exception};
use betterlite_auth::auth_key_lookup::error::KeyLookupError;
use betterlite_auth::auth_prefetch::fill::PrefetchError;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::end_user_identity::resolve::ResolveError;
use betterlite_auth::identity_grants::denial::PublicDenial;
use betterlite_auth::identity_store::error::IdentityStoreError;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::session_token_codec::builders::SessionTokenError;
use betterlite_auth::source_auth::source_identity;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTable};
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use chrono::DateTime;
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::runtime::Builder;

#[derive(Deserialize)]
pub(crate) struct Input {
    scenarios: Vec<Scenario>,
}

#[derive(Deserialize)]
pub(crate) struct Scenario {
    presented: String,
    #[serde(default)]
    master_key: Option<String>,
    #[serde(default)]
    ui_login: Option<bool>,
    database: bool,
    #[serde(default)]
    max_end_user_budget_id: Option<String>,
    #[serde(default)]
    token: Option<BTreeMap<String, JsonData>>,
    #[serde(default)]
    blob_token: Option<BTreeMap<String, JsonData>>,
    #[serde(default)]
    end_user: Option<LiteLLMEndUserTable>,
    #[serde(default)]
    default_budget: Option<LiteLLMBudgetTable>,
    #[serde(default)]
    end_user_budget_error: Option<BudgetScript>,
    #[serde(default)]
    team: Option<LiteLLMTeamTableCachedObj>,
    #[serde(default)]
    refreshed_token: Option<BTreeMap<String, JsonData>>,
    #[serde(default)]
    user_header: Option<String>,
    now: String,
}

#[derive(Clone, Deserialize)]
struct BudgetScript {
    message: String,
    #[serde(default)]
    status_code: Option<u16>,
    llm_provider: String,
}

struct Ports {
    token: Option<UserAPIKeyAuth>,
    blob: Option<UserAPIKeyAuth>,
    end_user: Option<LiteLLMEndUserTable>,
    budget_error: Option<BudgetScript>,
    default_budget: Option<LiteLLMBudgetTable>,
    team: Option<LiteLLMTeamTableCachedObj>,
    refreshed: Option<UserAPIKeyAuth>,
}

pub(crate) struct Op;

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
            .map(|scenario| runtime.block_on(observe(scenario)))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(json!({"scenarios": answers}))
    }
}

async fn observe(scenario: &Scenario) -> Result<Value, Box<HelperError>> {
    let ports = build_ports(scenario)?;
    let master = scenario
        .master_key
        .as_deref()
        .map(|key| SecretString::from(key.to_owned()));
    let presented = SecretString::from(scenario.presented.clone());
    let now = DateTime::parse_from_rfc3339(&scenario.now).or_value_error()?;
    let request = CachedSessionRequest {
        api_key: &presented,
        resolved_token: None,
        raw_end_user_id: scenario.user_header.as_deref(),
        parent_otel_span: None,
        now,
    };
    let deps = CachedSessionDependencies {
        end_user_ids: &ports,
        prefetch: &ports,
        end_users: &ports,
        tokens: &ports,
        has_database: scenario.database,
        ui_login: scenario.ui_login,
        max_end_user_budget_id: scenario.max_end_user_budget_id.as_deref(),
        master_key: master.as_ref(),
    };
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .or_value_error()?;
    match runtime.block_on(cached_session(&deps, &request)) {
        Ok(outcome) => observe_outcome(&outcome, &scenario.presented),
        Err(failure) => Ok(denied(as_proxy_exception(failure.as_ref()).exception())),
    }
}

fn build_ports(scenario: &Scenario) -> Result<Ports, Box<HelperError>> {
    Ok(Ports {
        token: input_token(scenario.token.as_ref())?,
        blob: input_token(scenario.blob_token.as_ref())?,
        end_user: scenario.end_user.clone(),
        budget_error: scenario.end_user_budget_error.clone(),
        default_budget: scenario.default_budget.clone(),
        team: scenario.team.clone(),
        refreshed: input_token(scenario.refreshed_token.as_ref())?,
    })
}

fn input_token(
    fields: Option<&BTreeMap<String, JsonData>>,
) -> Result<Option<UserAPIKeyAuth>, Box<HelperError>> {
    match fields {
        None => Ok(None),
        Some(values) => Ok(Some(
            UserAPIKeyAuth::construct(AuthInput::Dict(values.clone())).or_value_error()?,
        )),
    }
}

fn observe_outcome(
    outcome: &CachedSessionOutcome,
    presented: &str,
) -> Result<Value, Box<HelperError>> {
    if let Some(token) = outcome.token.as_ref() {
        return allowed(token);
    }
    if outcome.is_master_key_valid {
        return Ok(json!({"outcome": "master-key-valid"}));
    }
    // an sk- key that resolved nowhere reaches the downstream lookup, which answers token_not_found_in_db;
    // anything else fails the malformed-key check before the lookup
    if presented.starts_with("sk-") {
        let failure = KeyLookupError::MissingKey {
            key: presented.to_owned(),
        }
        .failure();
        return Ok(denied(as_proxy_exception(&failure).exception()));
    }
    Ok(denied(&other_message_exception(
        "betterlite Virtual Key expected. Received=<redacted>, expected to start with 'sk-'.",
    )))
}

fn allowed(token: &UserAPIKeyAuth) -> Result<Value, Box<HelperError>> {
    let value = serde_json::to_value(token).or_value_error()?;
    Ok(json!({
        "outcome": "allowed",
        "user_role": field(&value, "user_role"),
        "via_virtual_key": source_identity(token).via_virtual_key,
        "end_user_id": field(&value, "end_user_id"),
        "end_user_tpm_limit": field(&value, "end_user_tpm_limit"),
        "end_user_rpm_limit": field(&value, "end_user_rpm_limit"),
        "end_user_tpd_limit": field(&value, "end_user_tpd_limit"),
        "end_user_max_budget": field(&value, "end_user_max_budget"),
        "allowed_model_region": field(&value, "allowed_model_region"),
        "has_end_user_object_permission": value
            .get("end_user_object_permission")
            .is_some_and(|permission| !permission.is_null()),
        "team_alias": field(&value, "team_alias"),
        "team_models": field(&value, "team_models"),
        "team_blocked": field(&value, "team_blocked"),
        "team_spend": field(&value, "team_spend"),
        "team_max_budget": field(&value, "team_max_budget"),
        "team_tpm_limit": field(&value, "team_tpm_limit"),
    }))
}

fn field(value: &Value, name: &str) -> Value {
    match value.get(name) {
        Some(field) => field.clone(),
        None => Value::Null,
    }
}

fn denied(exception: &ProxyException) -> Value {
    json!({
        "outcome": "denied",
        "error": {
            "type": exception.error_type,
            "param": exception.param,
            "code": exception.code,
            "message": exception.message,
        },
    })
}

#[async_trait]
impl EndUserIdSource for Ports {
    async fn resolve_end_user_id(
        &self,
        raw_end_user_id: Option<&str>,
    ) -> Result<Option<String>, ResolveError> {
        Ok(raw_end_user_id.map(str::to_owned))
    }
}

#[async_trait]
impl IdentityPrefetcher for Ports {
    async fn prefetch(&self, _cache_keys: &[String]) -> Result<(), PrefetchError> {
        Ok(())
    }
}

#[async_trait]
impl EndUserSource for Ports {
    async fn end_user_object(
        &self,
        _request: &EndUserRequest<'_>,
    ) -> Result<Option<LiteLLMEndUserTable>, EndUserSourceError> {
        if let Some(script) = self.budget_error.as_ref() {
            return Err(EndUserSourceError::BudgetExceeded {
                message: script.message.clone(),
                status_code: script.status_code,
                llm_provider: script.llm_provider.clone(),
            });
        }
        if let Some(object) = self.end_user.as_ref() {
            return Ok(Some(object.clone()));
        }
        Err(EndUserSourceError::Lookup(EndUserObjectError::NoDatabase))
    }

    async fn default_end_user_budget(
        &self,
    ) -> Result<Option<LiteLLMBudgetTable>, EndUserSourceError> {
        Ok(self.default_budget.clone())
    }
}

#[async_trait]
impl CachedTokenSource for Ports {
    async fn cached_token(
        &self,
        _hashed_token: &str,
    ) -> Result<UserAPIKeyAuth, IdentityStoreError> {
        match self.token.as_ref() {
            Some(token) => Ok(token.clone()),
            None => Err(IdentityStoreError::PrincipalMissingSourceKey),
        }
    }

    async fn blob_token(
        &self,
        _presented: &SecretString,
    ) -> Result<Option<UserAPIKeyAuth>, SessionTokenError> {
        Ok(self.blob.clone())
    }

    async fn refreshed_session_token(
        &self,
        token: &UserAPIKeyAuth,
    ) -> Result<UserAPIKeyAuth, PublicDenial> {
        match self.refreshed.as_ref() {
            Some(refreshed) => Ok(refreshed.clone()),
            None => Ok(token.clone()),
        }
    }

    async fn cached_team(
        &self,
        team_id: &str,
    ) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        match self.team.as_ref() {
            Some(team) => Ok(team.clone()),
            None => Err(TeamLookupError::NotInCache {
                team_id: team_id.to_owned(),
            }),
        }
    }

    async fn evict_key(&self, _presented: &SecretString) {}
}
