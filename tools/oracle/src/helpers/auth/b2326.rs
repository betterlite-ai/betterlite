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
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_models::model_registration::JsonObject;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_redis::request_batch::lock;
use chrono::{DateTime, FixedOffset};
use rust_decimal::Decimal;
use secrecy::SecretString;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::runtime::Builder;
use tokio_util::task::TaskTracker;

mod fakes;
mod report;

use self::fakes::{
    DbResolver, FixedClock, NeverZero, NoBudgetReset, NoDurations, NoModels, NoPrefetch, NoService,
    NoSpend, RecordingCache, SeededUsers,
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
    let users = user_lookup(input)?;
    let validation = validation(input, &clock, &users)?;
    let deps = MasterDatabaseDependencies {
        master_key: &master,
        enable_jwt_auth: false,
        resolver: &resolver,
        cache: &cache,
        validation: &validation,
    };
    let request = request(input, now)?;
    let answer = match Box::pin(master_database_auth(&deps, request)).await {
        Ok(outcome) => {
            let scheduled = lock(&cache.scheduled).clone();
            let cached = scheduled
                .first()
                .map(|(hashed_token, token)| (hashed_token.as_str(), token));
            success_report(&outcome.token, cached)?
        }
        Err(failure) => failure_report(&failure),
    };
    Ok(serde_json::to_value(answer)?)
}

fn user_lookup(input: &Input) -> Result<UserLookup, Box<HelperError>> {
    Ok(UserLookup {
        cache: Arc::new(SeededUsers {
            user: table(input.user_row.as_ref(), |spec| {
                let metadata = spec
                    .scim_active
                    .map(|active| json!({ "scim_active": active }));
                json!({ "user_id": spec.user_id, "metadata": metadata })
            })?,
        }),
        store: None,
        cadence: Arc::new(Cadence::new(CADENCE_MAX_SIZE, Arc::new(WallClock))),
        db_cache_expiry: USER_CACHE_TTL,
        budget_reset: Arc::new(NoBudgetReset),
        enrollment: Arc::new(NoDefaultTeams),
        tasks: TaskTracker::new(),
        defaults: None,
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).or_config_error()?),
    })
}

fn validation<'deps>(
    input: &Input,
    clock: &'deps FixedClock,
    users: &'deps UserLookup,
) -> Result<ValidationDependencies<'deps>, Box<HelperError>> {
    let minimum_length = i64::try_from(MINIMUM_CUSTOM_KEY_LENGTH).or_config_error()?;
    Ok(ValidationDependencies {
        has_database: input.has_database,
        // no configured model list means B750 never classifies a request as zero cost
        has_router: false,
        global_max_budget: Decimal::ZERO,
        minimum_custom_key_length: minimum_length,
        admin_name: LITELLM_PROXY_ADMIN_NAME,
        global_alert_emails: None,
        alert_fraction: Money::from_f64(ALERT_FRACTION),
        throttle_pct: None,
        clock,
        durations: &NoDurations,
        access: None,
        prefetch: &NoPrefetch,
        users: Some(users),
        models: &NoModels,
        zero_cost: &NeverZero,
        spend: &NoSpend,
        members: None,
        alerts: None,
        user_model_budget: None,
        key_budget: None,
        end_user_model_budget: None,
        teams: None,
        permissions: None,
        projects: None,
        global_spend: None,
        proxy_alerts: None,
        service: &NoService,
    })
}

fn request(
    input: &Input,
    now: DateTime<FixedOffset>,
) -> Result<MasterDatabaseRequest, Box<HelperError>> {
    Ok(MasterDatabaseRequest {
        presented: PresentedCredential::Text(SecretString::from(input.presented.clone())),
        is_master_key_valid: input.presented == input.master_key,
        resolved_token: input.cached_token.as_ref().map(token_from).transpose()?,
        request_data: JsonObject::new(),
        route: input.route.clone(),
        start_time: now,
        parent_otel_span: None,
        end_user_params: end_user_params(input.end_user_row.as_ref()),
        end_user_object: table(input.end_user_row.as_ref(), |spec| {
            json!({
                "user_id": spec.user_id,
                "blocked": false,
                "litellm_budget_table": {
                    "tpm_limit": spec.tpm_limit,
                    "rpm_limit": spec.rpm_limit,
                    "tpd_limit": spec.tpd_limit,
                },
            })
        })?,
    })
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

fn end_user_params(candidate: Option<&EndUserSpec>) -> EndUserParams {
    let Some(spec) = candidate else {
        return EndUserParams::default();
    };
    EndUserParams {
        end_user_id: Some(spec.user_id.clone()),
        end_user_tpm_limit: spec.tpm_limit,
        end_user_rpm_limit: spec.rpm_limit,
        end_user_tpd_limit: spec.tpd_limit,
        end_user_max_budget: None,
        end_user_model_max_budget: None,
        allowed_model_region: None,
    }
}

fn table<Spec, Row: DeserializeOwned>(
    candidate: Option<&Spec>,
    fields: fn(&Spec) -> Value,
) -> Result<Option<Row>, Box<HelperError>> {
    let Some(spec) = candidate else {
        return Ok(None);
    };
    Ok(Some(serde_json::from_value(fields(spec))?))
}
