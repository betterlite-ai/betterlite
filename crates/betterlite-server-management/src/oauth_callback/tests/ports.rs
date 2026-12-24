#![cfg(test)]

use super::super::Dashboard;
use crate::key_create_caller::CreateCaller;
use crate::password_login::error::LoginError;
use crate::password_login::experimental::ExperimentalIssuer;
use crate::proxy_request_contracts::user::NewUserRequest;
use crate::scim_access_reconciliation::membership::proxy_admin;
use crate::sso_browser_session::custom::CustomSso;
use crate::sso_browser_session::{BrowserSession, DashboardKey, DashboardKeys, Issued};
use crate::sso_identity_bridge::enrollment::InteractiveEnroller;
use crate::sso_user_sync::identity::SsoUserUpdateData;
use crate::sso_user_sync::service::{SsoSync, SsoUserLookup};
use crate::sso_user_sync::writes::SsoUserWrites;
use crate::user_fields::membership::{
    OrganizationAddCall, OrganizationAddError, OrganizationMemberAdder, TeamAddCall, TeamAddError,
    TeamMemberAdder,
};
use crate::user_fields::projections::{TeamIdsError, UserTeamRow};
use crate::user_management::fields::Fields;
use crate::user_management::{CreateEffects, CreateRun, CreateSettings};
use async_trait::async_trait;
use betterlite_auth::auth_user_lookup::cache::{UserCache, UserCacheError};
use betterlite_auth::identity::{AgentIdentityFailure, MicrosoftInteractiveSubject};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::session_token_codec::builders::SessionTokenError;
use betterlite_config::sso_browser_session::Policy;
use betterlite_config::sso_identity_bridge::SsoIdentityBridgeSettings;
use betterlite_config::sso_user_sync::Settings;
use betterlite_config::types::Config;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::key_user_writes::KeyUserWriteError;
use betterlite_db::sso_assertion_rows::PostgresAssertionRows;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_mcp::credential_contracts::byok_cache::SystemClock;
use betterlite_mcp::sso_assertions::cache::SsoAssertionCache;
use betterlite_mcp::sso_assertions::store::DbSsoAssertionStore;
use betterlite_secrets::secret_codec::{OsNonces, diagnostics::TracingDiagnostics};
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

pub(super) struct Database {
    pub(super) hook: Option<CustomSso>,
    pub(super) events: Mutex<Vec<String>>,
    pub(super) policy: Policy,
    pub(super) sync: Settings,
    pub(super) zones: TimeZoneDatabase,
    pub(super) auth: UserAPIKeyAuth,
    pub(super) caller: CreateCaller,
    pub(super) assertions: DbSsoAssertionStore<PostgresAssertionRows>,
}

impl Database {
    fn record(&self, event: &str) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event.to_owned());
    }
}

pub(super) fn database(config: &Config, env: &BTreeMap<String, String>) -> Database {
    let auth = proxy_admin().unwrap();
    let cipher = DbCipher {
        settings: config.general_settings.cipher.clone(),
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    };
    Database {
        hook: None,
        events: Mutex::default(),
        policy: Policy::load(config, env).unwrap(),
        sync: Settings::default(),
        zones: TimeZoneDatabase::from_env(),
        caller: CreateCaller::from_auth(&auth).unwrap(),
        auth,
        assertions: DbSsoAssertionStore {
            rows: None,
            cipher,
            cache: Arc::new(SsoAssertionCache {
                ttl: Duration::from_secs(30),
                max_size: 2,
                clock: Box::new(SystemClock),
                state: Mutex::default(),
            }),
            config_declares_id_jag: true,
        },
    }
}

impl Dashboard for Database {
    type Effects = Self;
    type Enroller = Self;
    fn prepare<'login>(
        &'login self,
        config: &'login Config,
        bridge: &'login SsoIdentityBridgeSettings,
    ) -> (BrowserSession<'login, Self>, CreateRun<'login, Self>) {
        let session = BrowserSession {
            config,
            bridge,
            policy: &self.policy,
            sync: SsoSync {
                settings: &self.sync,
                jwt: Some(&config.sections.jwt_settings),
                lookup: self,
                writes: self,
                cache: self,
                team_adder: self,
            },
            hook: self.hook.as_ref(),
            keys: Some(self),
            experimental: self,
            enroller: self,
            assertions: &self.assertions,
        };
        let run = CreateRun {
            effects: self,
            duplicates: None,
            team_rows: self,
            team_adder: self,
            org_adder: self,
            auth: &self.auth,
            caller: &self.caller,
            settings: CreateSettings {
                fields: &config.sections.user_fields,
                defaults: None,
                teams: &config.sections.default_user_teams,
                reset: &config.sections.budget_reset,
                clocks: ResetClocks {
                    reset_now: DateTime::<Utc>::UNIX_EPOCH,
                    calendar_now: DateTime::<Utc>::UNIX_EPOCH,
                    calendar_timezone: None,
                },
                zones: &self.zones,
            },
        };
        (session, run)
    }
}

#[async_trait]
impl SsoUserLookup for Database {
    async fn find_user(
        &self,
        user_id: Option<&str>,
        email: Option<&str>,
    ) -> Option<LiteLLMUserTable> {
        assert_eq!(email, Some("user@example.org"));
        self.record(user_id.unwrap());
        Some(
            serde_json::from_str(r#"{"user_id":"local","user_role":"internal_user_viewer"}"#)
                .unwrap(),
        )
    }
}
#[async_trait]
impl SsoUserWrites for Database {
    async fn write_update(
        &self,
        user_id: &str,
        data: &SsoUserUpdateData,
    ) -> Result<(), KeyUserWriteError> {
        assert_eq!(user_id, "local");
        let value = data
            .user_role
            .as_ref()
            .and_then(Option::as_deref)
            .unwrap_or("profile");
        self.record(value);
        Ok(())
    }
}
#[async_trait]
impl DashboardKeys for Database {
    async fn generate(&self, key: DashboardKey<'_>) -> Result<Issued, LoginError> {
        assert_eq!(key.values.user_id, "local");
        self.record(key.team_id);
        Ok(Issued {
            user_id: key.values.user_id.clone(),
            token: SecretString::from("session-key"),
        })
    }
}
impl ExperimentalIssuer for Database {
    fn mint(&self, _: &LiteLLMUserTable, _: DateTime<Utc>) -> Result<SecretString, LoginError> {
        self.record("experimental");
        Err(LoginError::Experimental(SessionTokenError::MissingSecret))
    }
}
impl InteractiveEnroller for Database {
    fn enroll_interactive_human(
        &self,
        _: &MicrosoftInteractiveSubject,
        _: &str,
    ) -> impl Future<Output = Result<(), AgentIdentityFailure>> + Send {
        self.record("enrolled");
        ready(Ok(()))
    }
}
#[async_trait]
impl UserCache for Database {
    async fn read(&self, _: &str) -> Result<Option<LiteLLMUserTable>, UserCacheError> {
        Ok(None)
    }
    async fn write(&self, key: &str, _: &LiteLLMUserTable, _: f64) -> Result<(), UserCacheError> {
        assert_eq!(key, "local");
        self.record("cached");
        Ok(())
    }
    fn management_ttl(&self) -> f64 {
        60.0
    }
}
#[async_trait]
impl TeamMemberAdder for Database {
    async fn add_member(&self, call: &TeamAddCall<'_>) -> Result<(), TeamAddError> {
        self.record(&call.request.team_id);
        Ok(())
    }
}
#[async_trait]
impl OrganizationMemberAdder for Database {
    async fn add_member(&self, _: OrganizationAddCall<'_>) -> Result<(), OrganizationAddError> {
        panic!("unexpected organization membership")
    }
}
#[async_trait]
impl UserTeamRow for Database {
    async fn teams_of(&self, _: &str) -> Result<Option<Vec<String>>, TeamIdsError> {
        Ok(None)
    }
}
#[async_trait]
impl CreateEffects for Database {
    type Error = Infallible;
    async fn object_permission(&self, _: &mut Fields) -> Result<(), Infallible> {
        panic!("unexpected user creation")
    }
    async fn generate_user(&self, _: &Fields) -> Result<Fields, Infallible> {
        panic!("unexpected user creation")
    }
    fn schedule_hook(&self, _: &NewUserRequest, _: &Fields, _: &UserAPIKeyAuth) {
        panic!("unexpected new user hook")
    }
}
