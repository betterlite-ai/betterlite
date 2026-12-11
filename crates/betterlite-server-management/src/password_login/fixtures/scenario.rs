use super::warnings::Warnings;
use super::{Effect, Fixture};
use crate::login_throttle::keys::LoginKeys;
use crate::login_throttle::local::{Clock, local_stores_with_limits};
use crate::login_throttle::throttle::LoginThrottle;
use crate::password_login::admin::AdminUpdate;
use crate::password_login::error::LoginError;
use crate::password_login::maintenance::Maintenance;
use crate::password_login::{LoginResult, PasswordAuthenticator as _, PasswordLogin};
use crate::password_policy::hashing::{OsSalts, PasswordHasher};
use crate::user_update::service::UpdateSettings;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::Sections;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use jsonwebtoken::{Algorithm, DecodingKey, Header, Validation, decode, decode_header};
use secrecy::ExposeSecret as _;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::PoisonError;
use std::sync::{Arc, Mutex};
use tracing::subscriber::set_default;
use tracing_subscriber::layer::SubscriberExt as _;

#[derive(Debug, Deserialize)]
pub struct Scenario {
    pub config: String,
    pub env: BTreeMap<String, String>,
    pub username: String,
    pub password: SecretString,
    pub master: Option<SecretString>,
    pub row: Option<LiteLLMUserTable>,
    #[serde(flatten)]
    pub gates: GateState,
    #[serde(flatten)]
    pub database: DatabaseState,
    pub now: DateTime<Utc>,
    pub breached: bool,
    pub failure: Option<String>,
    pub previous_failure: bool,
}

#[derive(Debug, Serialize)]
pub struct Outcome {
    pub warnings: Vec<String>,
    pub cookie: Option<CookieView>,
    pub result: Option<LoginResult>,
    pub error: Option<ErrorView>,
    pub effects: Vec<Effect>,
    pub failed_counter: bool,
}

#[derive(Debug, Serialize)]
pub struct ErrorView {
    #[serde(skip)]
    pub message: String,
    pub status: String,
    pub param: Option<String>,
    pub error_type: String,
    pub code: String,
}

#[cfg_attr(test, mutants::skip)]
impl From<LoginError> for ErrorView {
    fn from(error: LoginError) -> Self {
        if let LoginError::Proxy(proxy) = error {
            return Self {
                message: proxy.message,
                status: proxy.code.clone(),
                param: proxy.param,
                error_type: proxy.error_type,
                code: proxy.code,
            };
        }
        Self {
            message: error.to_string(),
            status: "500".to_owned(),
            param: None,
            error_type: "failure".to_owned(),
            code: "500".to_owned(),
        }
    }
}

#[cfg_attr(test, mutants::skip)]
pub async fn run(input: &Scenario) -> Result<Outcome, LoginError> {
    let warnings = Warnings::default();
    let subscriber = tracing_subscriber::registry().with(warnings.clone());
    let _guard = set_default(subscriber);
    let config = ConfigLoader {
        lookup: input.env.clone(),
    }
    .load(&input.config)
    .map_err(|error| LoginError::Configuration(Box::new(error)))?;
    let fixture = Fixture {
        row: input.row.clone(),
        failure: input.failure.clone(),
        breached: input.breached,
        check_enabled: config.sections.password_policy.check_breached_passwords,
        effects: Mutex::new(Vec::new()),
    };
    let throttle = throttle(input).await?;
    let keys = LoginKeys::of("fixture", &input.username);
    let attempted = invoke(input, &config.sections, &fixture, &throttle).await;
    let failed_counter = throttle.counters.get(&keys.pair_counter)?.is_some();
    Ok(observe(&fixture, &warnings, attempted, failed_counter))
}

#[cfg_attr(test, mutants::skip)]
fn observe(
    fixture: &Fixture,
    warnings: &Warnings,
    attempted: Result<(LoginResult, CookieView), LoginError>,
    failed_counter: bool,
) -> Outcome {
    let (result, cookie, error) = match attempted {
        Ok((result, cookie)) => (Some(result), Some(cookie), None),
        Err(error) => (None, None, Some(ErrorView::from(error))),
    };
    let warnings_seen = warnings
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    Outcome {
        warnings: warnings_seen,
        cookie,
        result,
        error,
        effects: fixture
            .effects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone(),
        failed_counter,
    }
}

#[cfg_attr(test, mutants::skip)]
async fn invoke(
    input: &Scenario,
    sections: &Sections,
    fixture: &Fixture,
    throttle: &LoginThrottle,
) -> Result<(LoginResult, CookieView), LoginError> {
    let now = || input.now;
    let timezone = TimeZoneDatabase::from_env();
    let hashing = PasswordHasher::new(OsSalts, 1);
    let maintenance = Maintenance {
        hashing: &hashing,
        breach: fixture,
        rehash_rows: input.database.global_db.then_some(fixture),
        clock: &now,
    };
    let settings = UpdateSettings {
        config: &sections.user_update,
        budget_reset: &sections.budget_reset,
        now: input.now,
        database: &timezone,
    };
    let service = PasswordLogin {
        sections,
        master_key: input.master.as_ref(),
        sso_ready: input.gates.sso_ready,
        rows: input.database.db_client.then_some(fixture),
        admin: AdminUpdate {
            settings,
            effects: fixture,
        },
        maintenance,
        keys: fixture,
        experimental: fixture,
        timezone: &timezone,
    };
    finish(&service, input, throttle).await
}

#[cfg_attr(test, mutants::skip)]
async fn finish(
    service: &PasswordLogin<'_>,
    input: &Scenario,
    throttle: &LoginThrottle,
) -> Result<(LoginResult, CookieView), LoginError> {
    let result = service
        .authenticate(&input.username, &input.password, throttle)
        .await?;
    let encoded = service.encode_session(&result, false)?;
    let mut validation = Validation::new(Algorithm::HS256);
    validation.validate_exp = false;
    let claims = decode::<JsonData>(
        encoded.expose_secret(),
        &DecodingKey::from_secret(
            input
                .master
                .as_ref()
                .map_or("", |secret| secret.expose_secret())
                .as_bytes(),
        ),
        &validation,
    )
    .map_err(LoginError::Jwt)?
    .claims;
    let header = decode_header(encoded.expose_secret()).map_err(LoginError::Jwt)?;
    Ok((result, CookieView { header, claims }))
}

#[cfg_attr(test, mutants::skip)]
impl Default for Scenario {
    fn default() -> Self {
        Self {
            config: "general_settings: {password_policy_check_breached_passwords: false}"
                .to_owned(),
            env: BTreeMap::from([("DATABASE_URL".to_owned(), String::new())]),
            username: "admin".to_owned(),
            password: SecretString::from("master"),
            master: Some(SecretString::from("master")),
            row: None,
            gates: GateState {
                sso_ready: false,
                blocked: false,
            },
            database: DatabaseState {
                db_client: true,
                global_db: true,
            },
            now: DateTime::UNIX_EPOCH,
            breached: false,
            failure: None,
            previous_failure: true,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct CookieView {
    pub header: Header,
    pub claims: JsonData,
}

#[derive(Debug, Deserialize)]
pub struct GateState {
    pub sso_ready: bool,
    pub blocked: bool,
}
#[derive(Debug, Deserialize)]
pub struct DatabaseState {
    pub db_client: bool,
    pub global_db: bool,
}

#[cfg_attr(test, mutants::skip)]
async fn throttle(input: &Scenario) -> Result<LoginThrottle, LoginError> {
    let clock: Clock = Arc::new(|| 0.0_f64);
    let stores = local_stores_with_limits(Arc::clone(&clock), 100, 100)?;
    let throttle = LoginThrottle {
        client_ip: "fixture".to_owned(),
        source_limit: None,
        user_limit: 5,
        window_seconds: 60,
        block_seconds: 60,
        enabled: true,
        counters: stores.counters,
        blocks: stores.blocks,
        clock,
        redis: None,
    };
    let keys = LoginKeys::of("fixture", &input.username);
    if input.previous_failure {
        throttle.record_failure(&input.username).await?;
    }
    if input.gates.blocked {
        throttle
            .blocks
            .set(&keys.pair_block, CacheValue::Integer(60), 60)?;
    }
    Ok(throttle)
}
