mod builders;
pub mod dashboard;
pub mod settings;
mod storage;
pub(crate) mod tests;

use self::builders::entry_state;
use self::dashboard::{Database, Session};
use self::settings::Generation;
use self::storage::Mappings;
use crate::cli_login_flow::{self, Login, cache::Local};
use crate::cli_poll_grants;
use crate::microsoft_group_sync::teams::SsoTeamService;
use crate::oauth_callback::{self, cli::Completion};
use crate::saml_callback::{self, AcsState};
use crate::saml_entrypoints::{
    error::internal_error, routes::routes as saml_routes, state::SamlEntrypointsState,
};
use crate::sso_identity_bridge::enrollment::InteractiveEnroller;
use crate::sso_login_entry;
use crate::sso_login_entry::state::{GoogleLogin, SharedEntropy, SsoLoginEntryState};
use crate::sso_login_entry::verifier::VerifierStore;
use crate::sso_pkce::verifier_cache::VerifierCache;
use crate::sso_return_targets::login_code::LoginCodeCache;
use crate::sso_settings_routes::state::SsoEnvironment as _;
use crate::sso_status_debug::{self, backend::Backend, diagnostic::Capture};
use crate::user_management::CreateEffects;
use axum::Router;
use axum::extract::Request;
use axum::response::Response;
use betterlite_auth::saml_assertion::binding::SamlReplayCache;
use betterlite_auth::saml_provider::cache::SamlCache;
use betterlite_auth::saml_provider::fetch::MetadataFetcher;
use betterlite_config::cli_attribution::cli_claim_map;
use betterlite_config::loader::ConfigError;
use betterlite_config::saml_assertion::load_saml_assertion_policy;
use betterlite_config::sso::Snapshot;
use betterlite_config::sso_browser_session::Policy;
use betterlite_config::sso_user_sync::Settings;
use betterlite_config::types::Config;
use betterlite_db::sso_assertion_rows::PostgresAssertionRows;
use betterlite_http::proxy::ProxiedClient;
use betterlite_mcp::sso_assertions::store::DbSsoAssertionStore;
use chrono::{DateTime, Utc};
use std::convert::Infallible;
use std::sync::Arc;
use tokio::sync::watch;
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
type Callbacks<Redis, User, Effects, Enroller> =
    oauth_callback::Services<Mappings, Arc<Redis>, Arc<User>, Session<Effects, Enroller>>;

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
}
