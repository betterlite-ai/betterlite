#![cfg(test)]

use super::super::Ports;
use super::super::dashboard::Database;
use crate::key_create_caller::CreateCaller;
use crate::microsoft_group_sync::error::GraphSyncError;
use crate::microsoft_group_sync::teams::SsoTeamService;
use crate::password_login::error::LoginError;
use crate::password_login::experimental::ExperimentalIssuer;
use crate::proxy_request_contracts::user::NewUserRequest;
use crate::saml_entrypoints::fetch::ProxiedMetadataFetcher;
use crate::scim_access_reconciliation::membership::proxy_admin;
use crate::sso_browser_session::{DashboardKey, DashboardKeys, Issued};
use crate::sso_identity_bridge::enrollment::InteractiveEnroller;
use crate::sso_login_entry::state::{GoogleLogin, SharedEntropy};
use crate::sso_login_entry::verifier::{VerifierStore, VerifierStoreError};
use crate::sso_pkce::verifier_cache::{CacheRead, PkceCacheEntry, PkceCacheKind, VerifierCache};
use crate::sso_return_targets::login_code::{CacheWriteError, LoginCode, LoginCodeCache};
use crate::sso_user_sync::identity::SsoUserUpdateData;
use crate::sso_user_sync::service::SsoUserLookup;
use crate::sso_user_sync::writes::SsoUserWrites;
use crate::team_request_contracts::create::NewTeamRequest;
use crate::user_fields::duplicates::{DuplicateLookupError, DuplicateQuery, DuplicateUserLookup};
use crate::user_fields::membership::{
    OrganizationAddCall, OrganizationAddError, OrganizationMemberAdder, TeamAddCall, TeamAddError,
    TeamMemberAdder,
};
use crate::user_fields::projections::{TeamIdsError, UserTeamRow};
use crate::user_management::CreateEffects;
use crate::user_management::fields::Fields;
use async_trait::async_trait;
use betterlite_auth::auth_cache::AuthCacheError;
use betterlite_auth::auth_user_lookup::cache::{UserCache, UserCacheError};
use betterlite_auth::identity::{AgentIdentityFailure, MicrosoftInteractiveSubject};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::saml_provider::cache::SamlCache;
use betterlite_auth::saml_provider::idp_metadata::IdpSettings;
use betterlite_auth::sso_mappings::repository::SsoSettingsRows;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::key_user_writes::KeyUserWriteError;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_http::proxy::ProxiedClient;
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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

#[derive(Default)]
pub(super) struct Data {
    pub(super) pause: AtomicBool,
    pub(super) resume: Notify,
    pub(super) reads: AtomicUsize,
    pub(super) users: Mutex<Vec<String>>,
    pub(super) models: Mutex<Vec<JsonData>>,
    pub(super) saml: Mutex<Vec<String>>,
    pub(super) verifiers: Mutex<BTreeMap<String, SecretString>>,
}

pub(super) fn ports(config: &Config, data: &Arc<Data>) -> Ports<Data, Data, Data, Data> {
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    let cache = SsoAssertionCache {
        ttl: Duration::from_secs(30),
        max_size: 2,
        clock: Box::new(SystemClock),
        state: Mutex::default(),
    };
    Ports {
        assertions: Arc::new(DbSsoAssertionStore {
            rows: None,
            cipher: DbCipher {
                settings: config.general_settings.cipher.clone(),
                nonces: OsNonces,
                diagnostics: TracingDiagnostics,
            },
            cache: Arc::new(cache),
            config_declares_id_jag: false,
        }),

        database: None,
        transport: Arc::new(ProxiedClient::outbound(&policy).unwrap()),
        fetcher: Arc::new(ProxiedMetadataFetcher::new(&policy).unwrap()),
        clock: Arc::new(|| DateTime::from_timestamp(1_796_000_000, 0).unwrap()),
        google: GoogleLogin::default(),
        entropy: SharedEntropy::default(),
        redis: None,
        user: Arc::clone(data),
        teams: Arc::new(Data::default()),
        row_count: Arc::new(|| 47),
    }
}

pub(super) fn database(data: &Arc<Data>) -> Database<Data, Data> {
    let auth = proxy_admin().unwrap();
    Database {
        rows: Arc::<Data>::clone(data),
        effects: Arc::clone(data),
        lookup: Arc::new(Data::default()),
        writes: Arc::new(Data::default()),
        cache: Arc::new(Data::default()),
        duplicates: Arc::new(Data::default()),
        team_rows: Arc::new(Data::default()),
        team_adder: Arc::new(Data::default()),
        org_adder: Arc::new(Data::default()),
        enroller: Arc::clone(data),
        keys: Arc::<Data>::clone(data),
        experimental: Arc::new(Data::default()),
        zones: TimeZoneDatabase::from_env(),
        caller: CreateCaller::from_auth(&auth).unwrap(),
        auth,
    }
}

#[async_trait]
impl SsoSettingsRows for Data {
    async fn stored_sso_settings(&self) -> Result<Option<String>, TableError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        if self.pause.swap(false, Ordering::SeqCst) {
            self.resume.notified().await;
        }
        Ok(Some("{}".to_owned()))
    }
}

#[async_trait]
impl VerifierStore for Data {
    async fn store(&self, key: &str, value: &SecretString) -> Result<(), VerifierStoreError> {
        self.verifiers
            .lock()
            .unwrap()
            .insert(key.to_owned(), value.clone());
        Ok(())
    }
}

#[async_trait]
impl VerifierCache for Data {
    fn kind(&self) -> PkceCacheKind {
        PkceCacheKind::UserCache
    }
    async fn read(&self, key: &str) -> CacheRead {
        self.verifiers
            .lock()
            .unwrap()
            .get(key)
            .map_or(CacheRead::Miss, |value| {
                CacheRead::Found(PkceCacheEntry::Verifier(value.clone()))
            })
    }
    async fn delete(&self, key: &str) {
        self.verifiers.lock().unwrap().remove(key);
    }
}

#[async_trait]
impl SamlCache for Data {
    async fn get_idp_settings(&self, key: &str) -> Result<Option<IdpSettings>, AuthCacheError> {
        assert!(key.starts_with("saml_idp_settings:"));
        Ok(Some(IdpSettings {
            entity_id: Some("https://idp.example/metadata".to_owned()),
            sso_url: Some("https://idp.example/sso".to_owned()),
            x509_cert: Some("MIICERT".to_owned()),
            slo_url: None,
            name_id_format: None,
            want_authn_requests_signed: None,
            x509_cert_multi: None,
        }))
    }
    async fn put_idp_settings(
        &self,
        _: &str,
        _: &IdpSettings,
        _: f64,
    ) -> Result<(), AuthCacheError> {
        panic!("cached metadata was ignored")
    }
    async fn put_authn_request(&self, key: &str, _: f64) -> Result<(), AuthCacheError> {
        assert!(key.starts_with("saml_authn_request:"));
        self.saml.lock().unwrap().push(key.to_owned());
        Ok(())
    }
}

#[async_trait]
impl LoginCodeCache for Data {
    async fn store_login_code(
        &self,
        key: &str,
        _: &LoginCode<'_>,
        _: f64,
    ) -> Result<(), CacheWriteError> {
        self.users.lock().unwrap().push(key.to_owned());
        Ok(())
    }
}

#[async_trait]
impl SsoUserLookup for Data {
    async fn find_user(&self, id: Option<&str>, _: Option<&str>) -> Option<LiteLLMUserTable> {
        let mut row: LiteLLMUserTable = serde_json::from_str(r#"{"user_id":"local"}"#).unwrap();
        row.user_id = id.unwrap().to_owned();
        Some(row)
    }
}
#[async_trait]
impl SsoUserWrites for Data {
    async fn write_update(&self, _: &str, _: &SsoUserUpdateData) -> Result<(), KeyUserWriteError> {
        Ok(())
    }
}
#[async_trait]
impl DashboardKeys for Data {
    async fn generate(&self, key: DashboardKey<'_>) -> Result<Issued, LoginError> {
        self.users.lock().unwrap().push(key.values.user_id.clone());
        self.models.lock().unwrap().clone_from(&key.values.models);
        Ok(Issued {
            user_id: key.values.user_id.clone(),
            token: SecretString::from("issued"),
        })
    }
}
impl ExperimentalIssuer for Data {
    fn mint(&self, _: &LiteLLMUserTable, _: DateTime<Utc>) -> Result<SecretString, LoginError> {
        panic!("unexpected issuer")
    }
}
impl InteractiveEnroller for Data {
    fn enroll_interactive_human(
        &self,
        _: &MicrosoftInteractiveSubject,
        _: &str,
    ) -> impl Future<Output = Result<(), AgentIdentityFailure>> + Send {
        ready(Ok(()))
    }
}
#[async_trait]
impl UserCache for Data {
    async fn read(&self, _: &str) -> Result<Option<LiteLLMUserTable>, UserCacheError> {
        Ok(None)
    }
    async fn write(&self, _: &str, _: &LiteLLMUserTable, _: f64) -> Result<(), UserCacheError> {
        Ok(())
    }
    fn management_ttl(&self) -> f64 {
        30.0
    }
}
#[async_trait]
impl DuplicateUserLookup for Data {
    async fn existing_value(
        &self,
        _: &DuplicateQuery<'_>,
    ) -> Result<Option<String>, DuplicateLookupError> {
        panic!("unexpected duplicate check")
    }
}
#[async_trait]
impl TeamMemberAdder for Data {
    async fn add_member(&self, _: &TeamAddCall<'_>) -> Result<(), TeamAddError> {
        panic!("unexpected team")
    }
}
#[async_trait]
impl OrganizationMemberAdder for Data {
    async fn add_member(&self, _: OrganizationAddCall<'_>) -> Result<(), OrganizationAddError> {
        panic!("unexpected org")
    }
}
#[async_trait]
impl UserTeamRow for Data {
    async fn teams_of(&self, _: &str) -> Result<Option<Vec<String>>, TeamIdsError> {
        Ok(None)
    }
}
#[async_trait]
impl CreateEffects for Data {
    type Error = Infallible;
    async fn object_permission(&self, _: &mut Fields) -> Result<(), Infallible> {
        panic!("unexpected permissions")
    }
    async fn generate_user(&self, _: &Fields) -> Result<Fields, Infallible> {
        panic!("unexpected insert")
    }
    fn schedule_hook(&self, _: &NewUserRequest, _: &Fields, _: &UserAPIKeyAuth) {
        panic!("unexpected user hook")
    }
}
#[async_trait]
impl SsoTeamService for Data {
    fn has_database(&self) -> bool {
        true
    }
    async fn team_exists(&self, _: &str) -> Result<bool, GraphSyncError> {
        panic!("unexpected team check")
    }
    async fn create_team(
        &self,
        _: &NewTeamRequest,
        _: &UserAPIKeyAuth,
    ) -> Result<(), GraphSyncError> {
        panic!("unexpected team creation")
    }
}
