#![cfg(test)]

use crate::admin_setup::ProxyAvailability;
use crate::microsoft_group_sync::error::GraphSyncError;
use crate::microsoft_group_sync::teams::SsoTeamService;
use crate::sso_login_entry::state::SamlLogin;
use crate::sso_login_entry::state::{GoogleLogin, SharedEntropy, SsoLoginEntryState};
use crate::sso_login_entry::verifier::VerifierStores;
use crate::sso_login_entry::verifier::{VerifierStore, VerifierStoreError};
use crate::sso_pkce::verifier_cache::{CacheRead, PkceCacheEntry, PkceCacheKind, VerifierCache};
use crate::sso_return_targets::login_code::{CacheWriteError, LoginCode, LoginCodeCache};
use crate::sso_status_debug::backend::Backend;
use crate::team_request_contracts::create::NewTeamRequest;
use async_trait::async_trait;
use betterlite_auth::jwt_claims::handler::JwtHandler;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::saml_provider::error::SamlProviderError;
use betterlite_auth::saml_provider::provider::{LoginRedirect, ProviderUrls};
use betterlite_auth::sso_mappings::repository::SsoSettingsRows;
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_config::generic_sso_callback::GenericSsoCallbackSettings;
use betterlite_config::microsoft_group_sync::load_graph_settings;
use betterlite_config::microsoft_login::load_microsoft_settings;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::settings::{Section, SettingsStore};
use betterlite_config::sso_claims::load_claim_attributes;
use betterlite_config::sso_login_entry::load_login_entry_settings;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_server_base::custom_url::CustomUrls;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

pub(super) struct Ports;

#[async_trait]
impl SamlLogin for Ports {
    async fn login(&self, _: &ProviderUrls, _: &str) -> Result<LoginRedirect, SamlProviderError> {
        panic!("unexpected SAML login")
    }
}

#[async_trait]
impl SsoTeamService for Ports {
    fn has_database(&self) -> bool {
        true
    }
    async fn team_exists(&self, _: &str) -> Result<bool, GraphSyncError> {
        Ok(true)
    }
    async fn create_team(
        &self,
        _: &NewTeamRequest,
        _: &UserAPIKeyAuth,
    ) -> Result<(), GraphSyncError> {
        panic!("unexpected team creation")
    }
}

#[async_trait]
impl SsoSettingsRows for Ports {
    async fn stored_sso_settings(&self) -> Result<Option<String>, TableError> {
        Ok(None)
    }
}

#[async_trait]
impl VerifierStore for Ports {
    async fn store(&self, _: &str, _: &SecretString) -> Result<(), VerifierStoreError> {
        panic!("unexpected verifier write")
    }
}

#[async_trait]
impl VerifierCache for Ports {
    fn kind(&self) -> PkceCacheKind {
        PkceCacheKind::UserCache
    }
    async fn read(&self, key: &str) -> CacheRead {
        assert_eq!(key, "pkce_verifier:bound");
        CacheRead::Found(PkceCacheEntry::Verifier(SecretString::from("proof")))
    }
    async fn delete(&self, _: &str) {
        panic!("rejected verifier was consumed")
    }
}

#[async_trait]
impl LoginCodeCache for Ports {
    async fn store_login_code(
        &self,
        _: &str,
        _: &LoginCode<'_>,
        _: f64,
    ) -> Result<(), CacheWriteError> {
        panic!("unexpected cross-origin login")
    }
}

pub(super) fn providers(
    config: &Config,
    env: &BTreeMap<String, String>,
) -> Backend<Ports, Ports, Ports> {
    let general = SettingsStore::from(Section::GeneralSettings);
    let settings = load_login_entry_settings(config, &general, env).unwrap();
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), env).unwrap();
    let login = SsoLoginEntryState {
        availability: ProxyAvailability {
            has_master_key: config.general_settings.master_key.is_some(),
            has_database: true,
        },
        saml: Arc::new(Ports),
        verifiers: VerifierStores {
            redis: None,
            user: Arc::new(Ports),
        },
        google: GoogleLogin {
            discovery_url: env.get("TEST_DISCOVERY").cloned(),
            allow_insecure_http: true,
        },
        trusted_network: TrustedNetworkSettings::default(),
        custom_urls: CustomUrls {
            proxy_base_url: env.get("PROXY_BASE_URL").cloned(),
        },
        settings: Arc::new(settings),
        entropy: SharedEntropy::default(),
        transport: Arc::new(ProxiedClient::outbound(&Arc::new(policy)).unwrap()),
    };
    let mut jwt = JwtHandler::default();
    jwt.settings.team_ids_jwt_field = Some("teams".to_owned());
    Backend {
        login,
        jwt,
        rows: Ports,
        user: Ports,
        redis: None,
        attributes: load_claim_attributes(env),
        groups: config.sections.sso_callback_input.clone(),
        callback_settings: GenericSsoCallbackSettings::default(),
        microsoft: load_microsoft_settings(env),
        graph: load_graph_settings("{}", env).unwrap(),
        teams: Arc::new(Ports),
    }
}

pub(super) fn endpoint(body: &str) -> Serving {
    serve(
        reply("200 OK", &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .unwrap()
}

pub(super) struct Provider {
    pub(super) env: BTreeMap<String, String>,
    pub(super) token: Serving,
    pub(super) profile: Serving,
}

pub(super) fn provider(prefix: &str, token_body: &str) -> Provider {
    let token = endpoint(token_body);
    let profile = endpoint(
        r#"{"id":"ms","sub":"google","preferred_username":"oidc","email":"User@example.org","userPrincipalName":"User@example.org","email_verified":true,"groups":["staff"],"teams":["ops"],"roles":["staff"]}"#,
    );
    let env = BTreeMap::from([
        ("DISABLE_ADMIN_UI".to_owned(), "true".to_owned()),
        ("GENERIC_CLIENT_ID".to_owned(), "lower".to_owned()),
        ("GENERIC_INCLUDE_CLIENT_ID".to_owned(), "true".to_owned()),
        ("MICROSOFT_TENANT".to_owned(), "tenant".to_owned()),
        (format!("{prefix}_CLIENT_SECRET"), "secret".to_owned()),
        (
            format!("{prefix}_AUTHORIZATION_ENDPOINT"),
            "https://idp.example.org/authorize".to_owned(),
        ),
        (
            format!("{prefix}_TOKEN_ENDPOINT"),
            format!("http://{}/token", token.address),
        ),
        (
            format!("{prefix}_USERINFO_ENDPOINT"),
            format!("http://{}/profile", profile.address),
        ),
    ]);
    Provider {
        env,
        token,
        profile,
    }
}
