#![cfg(test)]

use super::super::policy::ProviderResult;
use super::super::{BrowserSession, Callback, DashboardKey, DashboardKeys, Issued, SessionError};
use crate::key_create_caller::CreateCaller;
use crate::password_login::error::{LoginError, rejection};
use crate::proxy_request_contracts::user::NewUserRequest;
use crate::sso_identity_bridge::enrollment::InteractiveEnroller;
use crate::sso_return_targets::login_code::{LoginCodeCache, LoginCodeCaches};
use crate::sso_user_sync::identity::SsoUserUpdateData;
use crate::sso_user_sync::service::{SsoSync, SsoUserLookup};
use crate::sso_user_sync::writes::SsoUserWrites;
use crate::ui_session_token::UiSessionTokenError;
use crate::user_fields::membership::{
    OrganizationAddCall, OrganizationAddError, OrganizationMemberAdder, TeamAddCall, TeamAddError,
    TeamMemberAdder,
};
use crate::user_fields::projections::{TeamIdsError, UserTeamRow};
use crate::user_management::fields::Fields;
use crate::user_management::{CreateEffects, CreateRun, CreateSettings};
use async_trait::async_trait;
use axum::http::{StatusCode, header};
use axum::response::Response;
use betterlite_auth::auth_cache::{AuthCache, gateway_cache};
use betterlite_auth::identity::{AgentIdentityFailure, MicrosoftInteractiveSubject};
use betterlite_auth::jwt_claims::TypedValue;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::session_token_codec::builders::SessionTokenCodec;
use betterlite_auth::sso_types::identity::{LoginMethod, ReturnedUiTokenObject};
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::jwt_settings;
use betterlite_config::sections::jwt_settings::records::{RoleMap, UserRole};
use betterlite_config::sso_browser_session::Policy;
use betterlite_config::sso_identity_bridge::SsoIdentityBridgeSettings;
use betterlite_config::sso_user_sync::Settings;
use betterlite_config::types::Config;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::key_user_writes::KeyUserWriteError;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::sso_assertion_rows::PostgresAssertionRows;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_mcp::credential_contracts::byok_cache::SystemClock;
use betterlite_mcp::sso_assertions::assertion::SsoIdentityAssertion;
use betterlite_mcp::sso_assertions::cache::SsoAssertionCache;
use betterlite_mcp::sso_assertions::store::DbSsoAssertionStore;
use betterlite_postgres_fixture::{connection::PostgresFixture, pinned_schema};
use betterlite_secrets::secret_codec::{OsNonces, diagnostics::TracingDiagnostics};
use chrono::{DateTime, Utc};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use jiff::tz::TimeZoneDatabase;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Number;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_postgres::NoTls;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct LoginDb {
    store: PostgresStore,
    events: Mutex<Vec<&'static str>>,
    fail_key: bool,
}

#[async_trait]
impl DashboardKeys for LoginDb {
    async fn generate(&self, key: DashboardKey<'_>) -> Result<Issued, LoginError> {
        self.events.lock().unwrap().push("key");
        assert_eq!(key.spend, Decimal::ZERO);
        assert!(key.aliases.is_empty());
        assert!(key.config.is_empty());
        assert!(key.llm_router.is_none());
        assert_eq!(key.duration, "24h");
        assert_eq!(key.team_id, "litellm-dashboard");
        assert_eq!(key.key_max_budget, Some(Decimal::ONE));
        assert_eq!(key.values.user_id, "stored");
        assert_eq!(key.values.models, [JsonData::String("model".to_owned())]);
        assert_eq!(key.values.user_email.as_deref(), Some("user@example.org"));
        assert_eq!(key.values.user_role.as_deref(), Some("internal_user"));
        assert_eq!(key.values.max_budget, Some(Decimal::from(7_i32)));
        assert_eq!(key.values.budget_duration.as_deref(), Some("3d"));
        if self.fail_key {
            return Err(LoginError::from(rejection(500, "None", "key failed")));
        }
        let client = self.store.session().await?;
        let token = SecretString::from("sk-session");
        let hash = hash_token(token.expose_secret());
        let sql =
            r#"INSERT INTO "LiteLLM_VerificationToken" (token,user_id,team_id) VALUES ($1,$2,$3)"#;
        client
            .execute(sql, &[&hash, &key.values.user_id, &key.team_id])
            .await?;
        Ok(Issued {
            user_id: key.values.user_id.clone(),
            token,
        })
    }
}

#[async_trait]
impl SsoUserLookup for LoginDb {
    async fn find_user(
        &self,
        user_id: Option<&str>,
        email: Option<&str>,
    ) -> Option<LiteLLMUserTable> {
        self.events.lock().unwrap().push("lookup");
        assert_eq!(user_id, Some("subject"));
        assert_eq!(email, Some("user@example.org"));
        Some(
            serde_json::from_str(
                r#"{"user_id":"stored","models":["model"],"user_role":"internal_user_viewer"}"#,
            )
            .unwrap(),
        )
    }
}

#[async_trait]
impl SsoUserWrites for LoginDb {
    async fn write_update(
        &self,
        _id: &str,
        data: &SsoUserUpdateData,
    ) -> Result<(), KeyUserWriteError> {
        let role = data.user_role.as_ref().and_then(Option::as_deref);
        self.events.lock().unwrap().push(match role {
            Some("proxy_admin") => "promote",
            Some("internal_user") => "map",
            _ => "update",
        });
        Ok(())
    }
}

impl InteractiveEnroller for LoginDb {
    fn enroll_interactive_human(
        &self,
        _subject: &MicrosoftInteractiveSubject,
        user_id: &str,
    ) -> impl Future<Output = Result<(), AgentIdentityFailure>> + Send {
        assert_eq!(user_id, "stored");
        self.events.lock().unwrap().push("enroll");
        ready(Ok(()))
    }
}

#[async_trait]
impl TeamMemberAdder for LoginDb {
    async fn add_member(&self, _call: &TeamAddCall<'_>) -> Result<(), TeamAddError> {
        Ok(())
    }
}
#[async_trait]
impl OrganizationMemberAdder for LoginDb {
    async fn add_member(&self, _call: OrganizationAddCall<'_>) -> Result<(), OrganizationAddError> {
        Ok(())
    }
}
#[async_trait]
impl UserTeamRow for LoginDb {
    async fn teams_of(&self, _id: &str) -> Result<Option<Vec<String>>, TeamIdsError> {
        Ok(None)
    }
}
#[async_trait]
impl CreateEffects for LoginDb {
    type Error = Infallible;
    async fn object_permission(&self, _fields: &mut Fields) -> Result<(), Infallible> {
        Ok(())
    }
    async fn generate_user(&self, fields: &Fields) -> Result<Fields, Infallible> {
        Ok(fields.clone())
    }
    fn schedule_hook(&self, _request: &NewUserRequest, _response: &Fields, _auth: &UserAPIKeyAuth) {
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Denied,
    Experimental,
    Promoted,
    Restricted,
    NoMaster,
    NoDatabase,
    KeyFailure,
    NoIdentity,
}

#[rstest]
#[case::key_before_denial(Scenario::Denied)]
#[case::experimental_writes(Scenario::Experimental)]
#[case::promoted(Scenario::Promoted)]
#[case::group_before_lookup(Scenario::Restricted)]
#[case::missing_master(Scenario::NoMaster)]
#[case::missing_database(Scenario::NoDatabase)]
#[case::failed_write(Scenario::KeyFailure)]
#[case::missing_values(Scenario::NoIdentity)]
#[tokio::test]
async fn dashboard_writes(#[case] scenario: Scenario) {
    let url = Environment::parse_from(["sso"]).url.map(SecretString::from);
    let statements = pinned_schema::statements().await.unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
    let pool = Pool::builder(manager).build().unwrap();
    let store = PostgresStore {
        pool: Some(pool.clone()),
    };
    let db = LoginDb {
        store,
        events: Mutex::default(),
        fail_key: scenario == Scenario::KeyFailure,
    };
    let result = Box::pin(login(&db, scenario)).await;
    let rows = counts(&db).await;
    pool.close();
    fixture.close_async().await.unwrap();
    let events = db.events.into_inner().unwrap();
    check_effects(scenario, &events, rows);
    check_result(scenario, result);
}

async fn counts(db: &LoginDb) -> (usize, usize) {
    let client = db.store.session().await.unwrap();
    let rows = client
        .query(
            r#"SELECT user_id FROM "LiteLLM_VerificationToken" WHERE team_id='litellm-dashboard'"#,
            &[],
        )
        .await
        .unwrap();
    let retained = client
        .query(
            r#"SELECT user_id FROM "LiteLLM_SSOIdentityAssertion" WHERE user_id='stored'"#,
            &[],
        )
        .await
        .unwrap();
    (rows.len(), retained.len())
}

fn check_effects(scenario: Scenario, events: &[&str], rows: (usize, usize)) {
    let expected: &[&str] = match scenario {
        Scenario::NoDatabase | Scenario::Restricted | Scenario::NoIdentity => &[],
        Scenario::Denied | Scenario::KeyFailure => &["lookup", "update", "map", "key"],
        Scenario::Experimental | Scenario::NoMaster => {
            &["lookup", "update", "map", "key", "enroll"]
        }
        Scenario::Promoted => &["lookup", "update", "map", "key", "promote", "enroll"],
    };
    assert_eq!(events, expected);
    let expected_rows = match scenario {
        Scenario::NoDatabase
        | Scenario::Restricted
        | Scenario::NoIdentity
        | Scenario::KeyFailure => (0, 0),
        Scenario::Denied => (1, 0),
        Scenario::Experimental | Scenario::Promoted | Scenario::NoMaster => (1, 1),
    };
    assert_eq!(rows, expected_rows);
}

fn check_result(scenario: Scenario, result: Result<Response, SessionError>) {
    match scenario {
        Scenario::Denied => check_denial(&result, "401"),
        Scenario::Restricted => check_denial(&result, "403"),
        Scenario::NoDatabase => check_denial(&result, "500"),
        Scenario::NoIdentity => {
            assert!(matches!(result, Err(SessionError::NoValues)));
        }
        Scenario::KeyFailure => {
            assert!(matches!(result, Err(SessionError::Credential(_))));
        }
        Scenario::NoMaster => {
            assert!(matches!(
                result,
                Err(SessionError::Signing(UiSessionTokenError::EmptyMasterKey))
            ));
        }
        Scenario::Experimental | Scenario::Promoted => {
            check_success(scenario, &result.unwrap());
        }
    }
}

fn check_denial(result: &Result<Response, SessionError>, code: &str) {
    assert!(matches!(
        result,
        Err(SessionError::Denied(denial)) if denial.code == code && !denial.message.contains("secret-marker")
    ));
}

fn check_success(scenario: Scenario, response: &Response) {
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers().get(header::LOCATION).unwrap();
    let token = cookie(response);
    if scenario == Scenario::Promoted {
        assert_eq!(token.user_role, "proxy_admin");
        assert_eq!(token.key.expose_secret(), "sk-session");
        assert_eq!(location, "/next");
    } else {
        assert_ne!(token.key.expose_secret(), "sk-session");
        assert_eq!(token.user_role, "internal_user");
        assert_eq!(location, "https://host/proxy/ui/?login=success");
    }
}

fn cookie(response: &Response) -> ReturnedUiTokenObject {
    let value = response
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(value.contains("Secure"));
    let jwt = value
        .strip_prefix("token=")
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let mut validation = Validation::new(Algorithm::HS256);
    validation.validate_exp = false;
    let token =
        decode::<ReturnedUiTokenObject>(jwt, &DecodingKey::from_secret(b"master"), &validation)
            .unwrap()
            .claims;
    assert!(token.premium_user.0);
    assert!(!token.password_reset_required.0);
    assert!(token.personal_key_creation_disabled.0);
    assert_eq!(token.server_root_path, "/proxy");
    assert_eq!(token.user_email.as_deref(), Some("user@example.org"));
    assert_eq!(token.auth_header_name, "X-Key");
    assert_eq!(token.login_method, LoginMethod::Sso);
    assert_eq!(token.user_id, "stored");
    assert!(!format!("{token:?}").contains("sk-session"));
    token
}

fn assertions(db: &LoginDb, cipher: DbCipher) -> DbSsoAssertionStore<PostgresAssertionRows> {
    let cache = SsoAssertionCache {
        ttl: Duration::from_secs(60),
        max_size: 10,
        clock: Box::new(SystemClock),
        state: Mutex::default(),
    };
    DbSsoAssertionStore {
        rows: Some(PostgresAssertionRows {
            store: db.store.clone(),
        }),
        cipher,
        cache: Arc::new(cache),
        config_declares_id_jag: true,
    }
}

async fn login(db: &LoginDb, scenario: Scenario) -> Result<Response, SessionError> {
    let (config, policy, jwt, settings) = configuration(scenario);
    let cache = local_cache();
    let store = assertions(db, cipher(&config));
    let codec = SessionTokenCodec {
        cipher: cipher(&config),
        max_ui_session_budget: Some(Decimal::ONE),
        cli_expiration_hours: 24,
    };
    let sync = SsoSync {
        settings: &settings,
        jwt: Some(&jwt),
        lookup: db,
        writes: db,
        cache: &cache,
        team_adder: db,
    };
    let service = BrowserSession {
        config: &config,
        policy: &policy,
        sync,
        hook: None,
        keys: (scenario != Scenario::NoDatabase).then_some(db),
        experimental: &codec,
        enroller: db,
        assertions: &store,
        bridge: &SsoIdentityBridgeSettings::default(),
    };
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(Fields::new())).unwrap();
    let caller = CreateCaller::from_auth(&auth).unwrap();
    let zones = TimeZoneDatabase::from_env();
    let run = create_run(db, &config, &auth, &caller, &zones);
    let response = Box::pin(invoke(&service, &run, &cache, scenario)).await?;
    if scenario == Scenario::Experimental {
        check_experimental(&codec, &response);
    }
    Ok(response)
}

fn check_experimental(
    codec: &SessionTokenCodec<OsNonces, TracingDiagnostics>,
    response: &Response,
) {
    let claims = cookie(response);
    let auth = codec
        .session_from_token(claims.key.expose_secret())
        .unwrap()
        .unwrap();
    let caller = CreateCaller::from_auth(&auth).unwrap();
    assert_eq!(caller.user_id.as_deref(), Some("stored"));
    assert!(caller.is_ui_session_token());
    assert_eq!(caller.max_budget, Some(Decimal::ONE));
}

fn configuration(scenario: Scenario) -> (Config, Policy, jwt_settings::Settings, Settings) {
    let lookup = BTreeMap::from([(
        "EXPERIMENTAL_UI_LOGIN".to_owned(),
        (scenario == Scenario::Experimental).to_string(),
    )]);
    let loader = ConfigLoader { lookup };
    let mode = match scenario {
        Scenario::Denied | Scenario::Promoted => "admin_only",
        Scenario::Restricted => "{type: restricted_sso_group, restricted_sso_group: engineering}",
        Scenario::Experimental
        | Scenario::NoMaster
        | Scenario::NoDatabase
        | Scenario::KeyFailure
        | Scenario::NoIdentity => "null",
    };
    let source = format!(
        "general_settings:
  master_key: master
  ui_access_mode: {mode}
  litellm_key_header_name: X-Key
  SERVER_ROOT_PATH: /proxy
litellm_settings:
  key_generation_settings:
    personal_key_generation: {{allowed_user_roles: [proxy_admin]}}"
    );
    let mut config = loader.load(&source).unwrap();
    let policy = Policy::load(&config, &loader.lookup).unwrap();
    if scenario == Scenario::NoMaster {
        config.general_settings.master_key = None;
    }
    let (jwt, settings) = sync_settings(&config, scenario);
    (config, policy, jwt, settings)
}

fn sync_settings(config: &Config, scenario: Scenario) -> (jwt_settings::Settings, Settings) {
    let mut jwt = config.sections.jwt_settings.clone();
    jwt.sync.sync_user_role_and_teams = true;
    jwt.sync.jwt_litellm_role_map = Some(vec![RoleMap {
        jwt_role: "staff".to_owned(),
        litellm_role: UserRole::InternalUser,
    }]);
    jwt.rbac.roles_jwt_field = Some("roles".to_owned());
    let settings = Settings {
        default_internal_user_params: None,
        proxy_admin_id: (scenario == Scenario::Promoted).then(|| "stored".to_owned()),
        max_internal_user_budget: Some(Number::from(7_i32)),
        internal_user_budget_duration: Some("3d".to_owned()),
    };
    (jwt, settings)
}
fn local_cache() -> AuthCache<DualCache<LocalMemoryOps>> {
    let memory = Arc::new(LocalMemoryOps::new(1024, Arc::new(|| 10.0_f64)).unwrap());
    gateway_cache(
        Arc::clone(&memory),
        memory,
        None,
        DualCacheSettings {
            default_in_memory_ttl: None,
            default_redis_ttl: None,
            batch_cache_expiry: None,
            max_redis_batch_cache_size: 10,
            redis_delete_chunk_size: 10,
        },
        45.0_f64,
    )
}
fn cipher(config: &Config) -> DbCipher {
    DbCipher {
        settings: config.general_settings.cipher.clone(),
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

fn create_run<'run>(
    db: &'run LoginDb,
    config: &'run Config,
    auth: &'run UserAPIKeyAuth,
    caller: &'run CreateCaller,
    zones: &'run TimeZoneDatabase,
) -> CreateRun<'run, LoginDb> {
    let now: DateTime<Utc> = "2026-01-01T00:00:00Z".parse().unwrap();
    let sections = &config.sections;
    CreateRun {
        effects: db,
        duplicates: None,
        team_rows: db,
        team_adder: db,
        org_adder: db,
        auth,
        caller,
        settings: CreateSettings {
            fields: &sections.user_fields,
            defaults: None,
            teams: &sections.default_user_teams,
            reset: &sections.budget_reset,
            clocks: ResetClocks {
                reset_now: now,
                calendar_now: now,
                calendar_timezone: None,
            },
            zones,
        },
    }
}

async fn invoke<C>(
    service: &BrowserSession<'_, LoginDb>,
    run: &CreateRun<'_, LoginDb>,
    cache: &C,
    scenario: Scenario,
) -> Result<Response, SessionError>
where
    C: LoginCodeCache,
{
    let raw = r#"{"id":"subject","email":"User@Example.ORG","team_ids":[],"extra_fields":{"access_token":"secret-marker"}}"#;
    let identity = serde_json::from_str(raw).unwrap();
    let (access, received) = claims(scenario);
    let input = Callback {
        result: if scenario == Scenario::NoIdentity {
            ProviderResult::Absent
        } else {
            ProviderResult::Custom(&identity)
        },
        generic_client_id: None,
        access_claims: access.as_ref(),
        received: Some(&received),
        subject: Some(&MicrosoftInteractiveSubject {
            issuer: String::new(),
            tenant_id: String::new(),
            oid: String::new(),
        }),
        assertion: Some(&SsoIdentityAssertion {
            id_token: SecretString::from("secret-marker"),
            refresh_token: None,
            issuer: None,
            expires_at: None,
        }),
        base_url: "https://host",
        root_path: "/proxy",
        secure: true,
        return_to: (scenario == Scenario::Promoted).then_some("/next"),
        control_plane_url: None,
        now: run.settings.clocks.reset_now,
    };
    assert!(format!("{input:?}").contains("secure: true"));
    assert!(!format!("{input:?}").contains("secret-marker"));
    let caches = LoginCodeCaches {
        redis: None::<&C>,
        user: cache,
    };
    service.issue(run, &input, caches).await
}

fn claims(scenario: Scenario) -> (Option<TypedValue>, TypedValue) {
    let staff = serde_json::from_str(r#"{"roles":["staff"]}"#).unwrap();
    let other = serde_json::from_str(r#"{"roles":["other"]}"#).unwrap();
    let empty = serde_json::from_str("{}").unwrap();
    match scenario {
        Scenario::Promoted => (Some(empty), staff),
        Scenario::NoMaster | Scenario::NoDatabase | Scenario::KeyFailure | Scenario::NoIdentity => {
            (None, staff)
        }
        Scenario::Denied | Scenario::Experimental | Scenario::Restricted => (Some(staff), other),
    }
}
