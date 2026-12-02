use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_key_budgets::money::Money;
use betterlite_auth::auth_key_validation::ports::Dependencies as ValidationDependencies;
use betterlite_auth::auth_model_budgets::end_user::EndUserParams;
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::auth_user_lookup::ports::NoDefaultTeams;
use betterlite_auth::master_database_auth::ports::{
    ConfiguredMaster, MasterDatabaseDependencies, PresentedCredential,
};
use betterlite_auth::master_database_auth::{MasterDatabaseRequest, master_database_auth};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_models::model_registration::JsonObject;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::DateTime;
use rust_decimal::Decimal;
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::json;
use tokio::runtime::Builder;
use tokio_util::task::TaskTracker;

mod fakes;
mod report;

use self::fakes::{
    AllowEndUser, AllowUserModel, DbResolver, FixedClock, NeverZero, NoAccess, NoBudgetReset,
    NoDurations, NoKeyBudget, NoModels, NoPrefetch, NoService, NoSpend, RecordingCache,
    SeededUsers,
};
use self::report::{failure_report, success_report};

// the width LiteLLM's B736 cadence keeps for its last-database-access map
const CADENCE_MAX_SIZE: usize = 100;
// the in-memory ttl validate_resolved_virtual_key's user lookup keeps its rows under
const USER_CACHE_TTL: i64 = 5;
// litellm_settings' default alert fraction, which no case reaches without a budget
const ALERT_FRACTION: f64 = 0.8;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    presented: String,
    master_key: String,
    has_database: bool,
    route: String,
    now: String,
    cached_token: Option<TokenSpec>,
    db_token: Option<TokenSpec>,
    end_user_row: Option<EndUserSpec>,
    user_row: Option<UserSpec>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenSpec {
    token: String,
    user_id: Option<String>,
    blocked: Option<bool>,
    expires: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EndUserSpec {
    user_id: String,
    tpm_limit: Option<i64>,
    rpm_limit: Option<i64>,
    tpd_limit: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UserSpec {
    user_id: String,
    scim_active: Option<bool>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_time()
            .build()
            .or_config_error()?;
        runtime.block_on(execute(input))
    }
}

// master_database_auth over the injected clock, cache, identity store and user lookup, reported as the case JSON
async fn execute(input: &Input) -> HelperResult {
    let now = DateTime::parse_from_rfc3339(&input.now).or_value_error()?;
    let clock = FixedClock { now };
    let master = ConfiguredMaster::Text(SecretString::from(input.master_key.clone()));
    let resolver = DbResolver {
        token: input.db_token.as_ref().map(token_from).transpose()?,
    };
    let cache = RecordingCache::default();
    let users = UserLookup {
        cache: Arc::new(SeededUsers {
            user: user_table(input.user_row.as_ref())?,
        }),
        store: None,
        cadence: Arc::new(Cadence::new(CADENCE_MAX_SIZE, Arc::new(WallClock))),
        db_cache_expiry: USER_CACHE_TTL,
        budget_reset: Arc::new(NoBudgetReset),
        enrollment: Arc::new(NoDefaultTeams),
        tasks: TaskTracker::new(),
        defaults: None,
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).or_config_error()?),
    };
    let durations = NoDurations;
    let access = NoAccess;
    let prefetch = NoPrefetch;
    let models = NoModels;
    let zero_cost = NeverZero;
    let spend = NoSpend;
    let user_model_budget = AllowUserModel;
    let key_budget = NoKeyBudget;
    let end_user_model_budget = AllowEndUser;
    let service = NoService;
    let minimum_length = i64::try_from(MINIMUM_CUSTOM_KEY_LENGTH).or_config_error()?;
    let validation = ValidationDependencies {
        has_database: input.has_database,
        // no configured model list means B750 never classifies a request as zero cost
        has_router: false,
        global_max_budget: Decimal::ZERO,
        minimum_custom_key_length: minimum_length,
        admin_name: LITELLM_PROXY_ADMIN_NAME,
        global_alert_emails: None,
        alert_fraction: Money::from_f64(ALERT_FRACTION),
        throttle_pct: None,
        clock: &clock,
        durations: &durations,
        access: &access,
        prefetch: &prefetch,
        users: Some(&users),
        models: &models,
        zero_cost: &zero_cost,
        spend: &spend,
        members: None,
        alerts: None,
        user_model_budget: &user_model_budget,
        key_budget: &key_budget,
        end_user_model_budget: &end_user_model_budget,
        teams: None,
        permissions: None,
        projects: None,
        global_spend: None,
        proxy_alerts: None,
        service: &service,
    };
    let deps = MasterDatabaseDependencies {
        master_key: &master,
        enable_jwt_auth: false,
        resolver: &resolver,
        cache: &cache,
        validation: &validation,
    };
    let request = MasterDatabaseRequest {
        presented: PresentedCredential::Text(SecretString::from(input.presented.clone())),
        is_master_key_valid: input.presented == input.master_key,
        resolved_token: input.cached_token.as_ref().map(token_from).transpose()?,
        request_data: JsonObject::new(),
        route: input.route.clone(),
        start_time: now,
        parent_otel_span: None,
        end_user_params: end_user_params(input.end_user_row.as_ref()),
        end_user_object: end_user_table(input.end_user_row.as_ref())?,
    };
    let answer = match master_database_auth(&deps, request).await {
        Ok(outcome) => {
            let scheduled = cache.scheduled();
            let cached = scheduled
                .first()
                .map(|(hashed_token, token)| (hashed_token.as_str(), token));
            success_report(&outcome.token, cached)?
        }
        Err(failure) => failure_report(&failure),
    };
    Ok(serde_json::to_value(answer)?)
}

// the resolved key a case seeds: a cache hit is supplied to the stage, and a database row reaches the identity store
fn token_from(spec: &TokenSpec) -> Result<UserAPIKeyAuth, Box<HelperError>> {
    let mut fields = BTreeMap::new();
    fields.insert("token".to_owned(), JsonData::String(spec.token.clone()));
    if let Some(user_id) = &spec.user_id {
        fields.insert("user_id".to_owned(), JsonData::String(user_id.clone()));
    }
    if let Some(blocked) = spec.blocked {
        fields.insert("blocked".to_owned(), JsonData::Bool(blocked));
    }
    if let Some(expires) = &spec.expires {
        fields.insert("expires".to_owned(), JsonData::String(expires.clone()));
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).or_value_error()
}

fn end_user_params(spec: Option<&EndUserSpec>) -> EndUserParams {
    let Some(spec) = spec else {
        return EndUserParams::default();
    };
    EndUserParams {
        end_user_id: Some(spec.user_id.clone()),
        end_user_tpm_limit: spec.tpm_limit,
        end_user_rpm_limit: spec.rpm_limit,
        end_user_tpd_limit: spec.tpd_limit,
        ..EndUserParams::default()
    }
}

// the request's end-user row the result overlay reads, with the budget the running end user carries
fn end_user_table(
    spec: Option<&EndUserSpec>,
) -> Result<Option<LiteLLMEndUserTable>, Box<HelperError>> {
    let Some(spec) = spec else {
        return Ok(None);
    };
    let row = json!({
        "user_id": spec.user_id,
        "blocked": false,
        "litellm_budget_table": {
            "tpm_limit": spec.tpm_limit,
            "rpm_limit": spec.rpm_limit,
            "tpd_limit": spec.tpd_limit,
        },
    });
    Ok(Some(serde_json::from_value(row)?))
}

// the user row B736 finds before it asks the database; a null scim_active leaves plain metadata off the row
fn user_table(spec: Option<&UserSpec>) -> Result<Option<LiteLLMUserTable>, Box<HelperError>> {
    let Some(spec) = spec else {
        return Ok(None);
    };
    let metadata = spec
        .scim_active
        .map(|active| json!({ "scim_active": active }));
    let row = json!({ "user_id": spec.user_id, "metadata": metadata });
    Ok(Some(serde_json::from_value(row)?))
}
