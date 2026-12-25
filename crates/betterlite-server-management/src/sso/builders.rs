use super::dashboard::Session;
use super::settings::Generation;
use super::storage::Mappings;
use super::{Callbacks, Exchange, Ports, Providers, Services};
use crate::admin_setup::ProxyAvailability;
use crate::cli_login_flow::{Login, cache::Local};
use crate::oauth_callback::{self, cli::Completion};
use crate::saml_callback::{self, AcsState};
use crate::saml_entrypoints::state::SamlEntrypointsState;
use crate::sso_identity_bridge::enrollment::InteractiveEnroller;
use crate::sso_login_entry::state::SsoLoginEntryState;
use crate::sso_login_entry::verifier::{VerifierStore, VerifierStores};
use crate::sso_pkce::verifier_cache::VerifierCache;
use crate::sso_return_targets::login_code::LoginCodeCache;
use crate::sso_settings_routes::state::SsoEnvironment as _;
use crate::sso_status_debug::{self, backend::Backend, diagnostic::Capture};
use crate::user_management::CreateEffects;
use betterlite_auth::jwt_claims::handler::JwtHandler;
use betterlite_auth::saml_assertion::binding::SamlReplayCache;
use betterlite_auth::saml_provider::cache::SamlCache;
use betterlite_auth::saml_provider::provider::SamlProvider;
#[cfg(not(feature = "saml"))]
use betterlite_auth::saml_provider::verify::UnavailableSamlVerifier as SignatureVerifier;
#[cfg(feature = "saml")]
use betterlite_auth::saml_signature::xmlsec::XmlSignatureVerifier as SignatureVerifier;
use betterlite_auth::trusted_network::cidr::CidrRanges;
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_config::cli_attribution::cli_claim_map;
use betterlite_config::generic_sso_callback::load_callback_settings;
use betterlite_config::loader::ConfigError;
use betterlite_config::microsoft_login::load_microsoft_settings;
use betterlite_config::saml_assertion::load_saml_assertion_policy;
use betterlite_config::saml_provider::SamlProviderSettings;
use betterlite_config::sso::Snapshot;
use betterlite_config::sso_browser_session::Policy;
use betterlite_config::sso_claims::load_claim_attributes;
use betterlite_config::sso_login_entry::LoginEntrySettings;
use betterlite_config::sso_user_sync::Settings;
use betterlite_config::types::Config;
use betterlite_server_base::custom_url::CustomUrls;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::{OnceCell, watch};

// the SAML entry and callback routes read only DISABLE_ADMIN_UI from the request-time environment
fn entry_state(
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
    #[must_use]
    pub fn services(self, current: watch::Receiver<Arc<Generation>>) -> Services {
        let local = Local::from_clock(Arc::clone(&self.clock));
        Services(Arc::new(move || {
            let generation = Arc::clone(&current.borrow());
            self.assemble(&generation, local.as_ref())
        }))
    }

    fn assemble(
        &self,
        generation: &Generation,
        local: Option<&Arc<Local>>,
    ) -> Result<Exchange, ConfigError> {
        let environment = generation.environment.snapshot();
        let view = Snapshot::load(&generation.config, &generation.general, &environment)?;
        let assertion = load_saml_assertion_policy(&environment)?;
        let config = view.config;
        let saml = self.saml(view.login.saml.clone());
        let login = self.entry(&config, view.login, &saml);
        let providers = Arc::new(self.backend(&config, login, &environment.values, generation));
        let cli = Login::load(&providers.login, &config, &generation.general, local)?;
        let completion = Completion {
            login: cli.clone(),
            claim_map: cli_claim_map(&environment),
        };
        let policies = (view.policy, view.sync, completion);
        let login_state = &providers.login;
        let entrypoints = entry_state(saml, login_state, environment.values);
        let dashboard = self.dashboard(&providers, &config, policies, generation);
        let acs = AcsState {
            entry: entrypoints.clone(),
            policy: assertion,
            services: dashboard.clone(),
        };
        Ok(Exchange {
            callback: oauth_callback::routes(move || dashboard.clone())
                .merge(saml_callback::routes(acs)),
            clock: Arc::clone(&self.clock),
            cli,
            login: login_state.clone(),
            status: sso_status_debug::State {
                config,
                diagnostic: Arc::new(Capture {
                    providers: login_state.settings.providers.clone(),
                    retention: Arc::clone(&self.assertions),
                }),
                flow: providers,
                row_count: Arc::clone(&self.row_count),
            },
            saml: entrypoints,
        })
    }

    // None without a database, which both callbacks answer before they read the request
    fn dashboard(
        &self,
        providers: &Arc<Providers<Redis, User>>,
        config: &Arc<Config>,
        policies: (Policy, Settings, Completion),
        generation: &Generation,
    ) -> Option<Arc<Callbacks<Redis, User, Effects, Enroller>>> {
        let (policy, sync, cli) = policies;
        self.database.as_ref().map(|db| {
            let dashboard = Session {
                db: Arc::clone(db),
                policy,
                sync,
                hook: generation.hook.clone(),
                clock: Arc::clone(&self.clock),
                assertions: Arc::clone(&self.assertions),
            };
            Arc::new(oauth_callback::Services {
                config: Arc::clone(config),
                providers: Arc::clone(providers),
                dashboard,
                cli,
            })
        })
    }

    fn saml(&self, settings: SamlProviderSettings) -> Arc<SamlProvider> {
        let clock = Arc::clone(&self.clock);
        Arc::new(SamlProvider {
            settings,
            cache: Arc::<User>::clone(&self.user),
            fetcher: Arc::clone(&self.fetcher),
            clock: Arc::new(move || clock().timestamp()),
            backend_available: true,
            verifier: Arc::new(SignatureVerifier),
        })
    }

    fn entry(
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

    fn backend(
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
