pub mod dashboard;
pub mod settings;
mod storage;
pub(crate) mod tests;

use self::dashboard::{Database, Session};
use self::settings::Generation;
use self::storage::Mappings;
use crate::admin_setup::ProxyAvailability;
use crate::cli_login_flow::{self, Login, cache::Local};
use crate::cli_poll_grants;
use crate::microsoft_group_sync::teams::SsoTeamService;
use crate::oauth_callback::{self, cli::Completion};
use crate::saml_entrypoints::{
    error::internal_error, routes::routes as saml_routes, state::SamlEntrypointsState,
};
use crate::sso_identity_bridge::enrollment::InteractiveEnroller;
use crate::sso_login_entry;
use crate::sso_login_entry::state::{GoogleLogin, SharedEntropy, SsoLoginEntryState};
use crate::sso_login_entry::verifier::{VerifierStore, VerifierStores};
use crate::sso_pkce::verifier_cache::VerifierCache;
use crate::sso_return_targets::login_code::LoginCodeCache;
use crate::sso_settings_routes::state::SsoEnvironment as _;
use crate::sso_status_debug::{self, backend::Backend, diagnostic::Capture};
use crate::user_management::CreateEffects;
use axum::Router;
use axum::extract::Request;
use axum::response::Response;
use betterlite_auth::jwt_claims::handler::JwtHandler;
use betterlite_auth::saml_provider::cache::SamlCache;
use betterlite_auth::saml_provider::fetch::MetadataFetcher;
use betterlite_auth::saml_provider::provider::SamlProvider;
use betterlite_auth::saml_provider::verify::UnavailableSamlVerifier;
use betterlite_auth::trusted_network::cidr::CidrRanges;
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_config::cli_attribution::cli_claim_map;
use betterlite_config::generic_sso_callback::load_callback_settings;
use betterlite_config::loader::ConfigError;
use betterlite_config::microsoft_login::load_microsoft_settings;
use betterlite_config::saml_provider::SamlProviderSettings;
use betterlite_config::sso::Snapshot;
use betterlite_config::sso_browser_session::Policy;
use betterlite_config::sso_claims::load_claim_attributes;
use betterlite_config::sso_login_entry::LoginEntrySettings;
use betterlite_config::sso_user_sync::Settings;
use betterlite_config::types::Config;
use betterlite_db::sso_assertion_rows::PostgresAssertionRows;
use betterlite_http::proxy::ProxiedClient;
use betterlite_mcp::sso_assertions::store::DbSsoAssertionStore;
use betterlite_server_base::custom_url::CustomUrls;
use chrono::{DateTime, Utc};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;
use tokio::sync::{OnceCell, watch};
use tower::layer::layer_fn;
use tower::{ServiceExt as _, service_fn};

pub struct Ports<Redis, User, Effects, Enroller> {
    pub assertions: Arc<DbSsoAssertionStore<PostgresAssertionRows>>,
    pub database: Option<Arc<Database<Effects, Enroller>>>,
    pub transport: Arc<ProxiedClient>,
    pub fetcher: Arc<dyn MetadataFetcher>,
    pub clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    pub google: GoogleLogin,
    pub entropy: SharedEntropy,
    pub redis: Option<Arc<Redis>>,
    pub user: Arc<User>,
    pub teams: Arc<dyn SsoTeamService>,
    pub row_count: Arc<dyn Fn() -> i64 + Send + Sync>,
}

struct Exchange {
    cli: Login,
    clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    login: SsoLoginEntryState,
    saml: SamlEntrypointsState,
    callback: Router,
    status: sso_status_debug::State,
}

type Providers<Redis, User> = Backend<Mappings, Arc<Redis>, Arc<User>>;

pub struct Services(Arc<dyn Fn() -> Result<Exchange, ConfigError> + Send + Sync>);

pub fn routes(services: &Services) -> Result<Router, ConfigError> {
    live(services, |exchange| {
        sso_status_debug::routes(exchange.status)
    })
}

pub fn public_routes(services: &Services) -> Result<Router, ConfigError> {
    live(services, |exchange| {
        sso_login_entry::routes(exchange.login, exchange.cli.clone())
            .merge(cli_poll_grants::routes(
                exchange.cli.stores.clone(),
                &exchange.status.config,
                exchange.cli.entropy.clone(),
                exchange.clock,
            ))
            .merge(cli_login_flow::routes(exchange.cli))
            .merge(saml_routes(exchange.saml))
            .merge(exchange.callback)
            .merge(sso_status_debug::debug_routes(exchange.status))
    })
}

// Keep only the owners' route table at mount time. Their concrete Axum states must come from this request.
fn live(services: &Services, compose: fn(Exchange) -> Router) -> Result<Router, ConfigError> {
    let current = Arc::clone(&services.0);
    let initial = compose(current()?);
    Ok(initial.route_layer(layer_fn(move |_mounted| {
        let load = Arc::clone(&current);
        service_fn(move |request: Request| dispatch(load().map(compose), request))
    })))
}

async fn dispatch(
    selected: Result<Router, ConfigError>,
    request: Request,
) -> Result<Response, Infallible> {
    match selected {
        Ok(router) => router.oneshot(request).await,
        Err(error) => {
            tracing::error!(category = error.category(), "SSO configuration is invalid");
            Ok(internal_error())
        }
    }
}

impl<Redis, User, Effects, Enroller> Ports<Redis, User, Effects, Enroller>
where
    Redis: VerifierStore + VerifierCache + LoginCodeCache + 'static,
    User: VerifierStore + VerifierCache + LoginCodeCache + SamlCache + 'static,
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
        let mut environment = generation.environment.snapshot();
        let view = Snapshot::load(&generation.config, &generation.general, &environment)?;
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
        environment
            .values
            .retain(|name, _| name == "DISABLE_ADMIN_UI");
        let login_state = &providers.login;
        let entrypoints = SamlEntrypointsState {
            provider: saml,
            custom_urls: login_state.custom_urls.clone(),
            trusted_network: login_state.trusted_network.clone(),
            environment: environment.values,
        };
        Ok(Exchange {
            callback: self.callback(&providers, &config, policies, generation),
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

    fn callback(
        &self,
        providers: &Arc<Providers<Redis, User>>,
        config: &Arc<Config>,
        policies: (Policy, Settings, Completion),
        generation: &Generation,
    ) -> Router {
        let (policy, sync, cli) = policies;
        let callback = self.database.as_ref().map(|db| {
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
        });
        oauth_callback::routes(move || callback.clone())
    }

    fn saml(&self, settings: SamlProviderSettings) -> Arc<SamlProvider> {
        let clock = Arc::clone(&self.clock);
        Arc::new(SamlProvider {
            settings,
            cache: Arc::<User>::clone(&self.user),
            fetcher: Arc::clone(&self.fetcher),
            clock: Arc::new(move || clock().timestamp()),
            backend_available: true,
            verifier: Arc::new(UnavailableSamlVerifier),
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
