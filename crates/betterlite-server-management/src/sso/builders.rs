use super::settings::Generation;
use super::storage::Mappings;
use super::{Ports, Providers};
use crate::admin_setup::ProxyAvailability;
use crate::saml_entrypoints::state::SamlEntrypointsState;
use crate::sso_identity_bridge::enrollment::InteractiveEnroller;
use crate::sso_login_entry::state::SsoLoginEntryState;
use crate::sso_login_entry::verifier::{VerifierStore, VerifierStores};
use crate::sso_pkce::verifier_cache::VerifierCache;
use crate::sso_return_targets::login_code::LoginCodeCache;
use crate::sso_status_debug::backend::Backend;
use crate::user_management::CreateEffects;
use betterlite_auth::jwt_claims::handler::JwtHandler;
use betterlite_auth::saml_assertion::binding::SamlReplayCache;
use betterlite_auth::saml_provider::cache::SamlCache;
use betterlite_auth::saml_provider::provider::SamlProvider;
#[cfg(not(feature = "saml"))]
use betterlite_auth::saml_provider::verify::UnavailableSamlVerifier;
#[cfg(feature = "saml")]
use betterlite_auth::saml_signature::xmlsec::XmlSignatureVerifier;
use betterlite_auth::trusted_network::cidr::CidrRanges;
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_config::generic_sso_callback::load_callback_settings;
use betterlite_config::microsoft_login::load_microsoft_settings;
use betterlite_config::saml_provider::SamlProviderSettings;
use betterlite_config::sso_claims::load_claim_attributes;
use betterlite_config::sso_login_entry::LoginEntrySettings;
use betterlite_config::types::Config;
use betterlite_server_base::custom_url::CustomUrls;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::OnceCell;

// the SAML entry and callback routes read only DISABLE_ADMIN_UI from the request-time environment
pub(super) fn entry_state(
    provider: Arc<SamlProvider>,
    login: &SsoLoginEntryState,
    mut environment: BTreeMap<String, String>,
) -> SamlEntrypointsState {
    environment.retain(|name, _| name == "DISABLE_ADMIN_UI");
    SamlEntrypointsState {
        provider,
        custom_urls: login.custom_urls.clone(),
        trusted_network: login.trusted_network.clone(),
        environment,
    }
}

impl<Redis, User, Effects, Enroller> Ports<Redis, User, Effects, Enroller>
where
    Redis: VerifierStore + VerifierCache + LoginCodeCache + 'static,
    User: VerifierStore + VerifierCache + LoginCodeCache + SamlCache + SamlReplayCache + 'static,
    Effects: CreateEffects + 'static,
    Enroller: InteractiveEnroller + Send + Sync + 'static,
{
    pub(super) fn saml(&self, settings: SamlProviderSettings) -> Arc<SamlProvider> {
        let clock = Arc::clone(&self.clock);
        Arc::new(SamlProvider {
            settings,
            cache: Arc::<User>::clone(&self.user),
            fetcher: Arc::clone(&self.fetcher),
            clock: Arc::new(move || clock().timestamp()),
            backend_available: true,
            #[cfg(feature = "saml")]
            verifier: Arc::new(XmlSignatureVerifier),
            #[cfg(not(feature = "saml"))]
            verifier: Arc::new(UnavailableSamlVerifier),
        })
    }

    pub(super) fn entry(
        &self,
        config: &Config,
        settings: LoginEntrySettings,
        saml: &Arc<SamlProvider>,
    ) -> SsoLoginEntryState {
        let network = &config.sections.trusted_network;
        let redis = self
            .redis
            .as_ref()
            .map(|cache| -> Arc<dyn VerifierStore> { Arc::<Redis>::clone(cache) });
        SsoLoginEntryState {
            settings: Arc::new(settings),
            availability: ProxyAvailability {
                has_master_key: config.general_settings.master_key.is_some(),
                has_database: self.database.is_some(),
            },
            saml: Arc::<SamlProvider>::clone(saml),
            custom_urls: CustomUrls {
                proxy_base_url: config.sections.sso_status_debug.proxy_base_url.clone(),
            },
            trusted_network: TrustedNetworkSettings {
                proxy_base_url: network.proxy_base_url.clone(),
                trusted_proxy_ranges: network.trusted_proxy_ranges.clone().map(CidrRanges::List),
                use_x_forwarded_for: network.use_x_forwarded_for,
                mcp_trusted_proxy_ranges: network.mcp_trusted_proxy_ranges.clone(),
                mcp_xff_num_trusted_hops: network.mcp_xff_num_trusted_hops,
            },
            transport: Arc::clone(&self.transport),
            verifiers: VerifierStores {
                redis,
                user: Arc::<User>::clone(&self.user),
            },
            entropy: self.entropy.clone(),
            google: self.google.clone(),
        }
    }

    pub(super) fn backend(
        &self,
        config: &Config,
        login: SsoLoginEntryState,
        env: &BTreeMap<String, String>,
        generation: &Generation,
    ) -> Providers<Redis, User> {
        let fields = &config.sections.jwt_settings.teams;
        let mut jwt = JwtHandler::default();
        jwt.settings
            .team_id_jwt_field
            .clone_from(&fields.team_id_jwt_field);
        jwt.settings
            .team_ids_jwt_field
            .clone_from(&fields.team_ids_jwt_field);
        Backend {
            login,
            jwt,
            rows: Mappings {
                rows: self.database.as_ref().map(|db| Arc::clone(&db.rows)),
                value: OnceCell::new(),
            },
            redis: self.redis.clone(),
            user: Arc::clone(&self.user),
            callback_settings: load_callback_settings(env),
            attributes: load_claim_attributes(env),
            groups: config.sections.sso_callback_input.clone(),
            microsoft: load_microsoft_settings(env),
            graph: generation.graph.clone(),
            teams: Arc::clone(&self.teams),
        }
    }
}
