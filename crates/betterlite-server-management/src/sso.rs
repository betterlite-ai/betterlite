mod builders;
pub mod dashboard;
pub mod settings;
mod storage;
pub(crate) mod tests;

use self::dashboard::{Database, Session};
use self::settings::Generation;
use self::storage::Mappings;
use crate::cli_login_flow::cache::Stores;
use crate::cli_login_flow::{self, Login};
use crate::cli_poll_grants;
use crate::microsoft_group_sync::teams::SsoTeamService;
use crate::oauth_callback;
use crate::saml_entrypoints::{
    error::internal_error, routes::routes as saml_routes, state::SamlEntrypointsState,
};
use crate::sso_login_entry;
use crate::sso_login_entry::state::{GoogleLogin, SharedEntropy, SsoLoginEntryState};
use crate::sso_settings_routes::state::SsoEnvironment as _;
use crate::sso_status_debug::{self, backend::Backend};
use axum::Router;
use axum::extract::Request;
use axum::response::Response;
use betterlite_auth::saml_provider::fetch::MetadataFetcher;
use betterlite_config::loader::ConfigError;
use betterlite_config::sections::Section as _;
use betterlite_config::sections::proxy_base_url;
use betterlite_db::sso_assertion_rows::PostgresAssertionRows;
use betterlite_http::proxy::ProxiedClient;
use betterlite_mcp::sso_assertions::store::DbSsoAssertionStore;
use betterlite_server_base::custom_url::CustomUrls;
use chrono::{DateTime, Utc};
use std::convert::Infallible;
use std::sync::Arc;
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

pub struct Mounted {
    pub keyed: Router,
    pub public: Router,
    pub stores: Stores,
    pub entropy: SharedEntropy,
}

impl Generation {
    /// The proxy base URL settings the shared login routes resolve from this generation's runtime environment.
    pub fn custom_urls(&self) -> Result<CustomUrls, ConfigError> {
        let environment = self.environment.snapshot();
        let settings = proxy_base_url::Raw::default().convert(&environment)?;
        Ok(CustomUrls {
            proxy_base_url: settings.proxy_base_url,
        })
    }
}

pub fn mount(services: &Services) -> Result<Mounted, ConfigError> {
    let exchange = (services.0)()?;
    let Login {
        stores, entropy, ..
    } = exchange.cli;
    let keyed = routes(services)?;
    let public = public_routes(services)?;
    Ok(Mounted {
        keyed,
        public,
        stores,
        entropy,
    })
}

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
