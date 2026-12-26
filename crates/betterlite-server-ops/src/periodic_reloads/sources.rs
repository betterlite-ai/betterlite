use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::catalog_source;
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::anthropic_beta_config::BetaConfigLoader;
use betterlite_core::api::anthropic_beta_config::matrix::BetaMatrix;
use betterlite_core::model_catalog_fetch::{FetchError, HttpFetch, TokioSleep};
use betterlite_db::gateway_request_tracking::GatewayRequestClock;
use betterlite_models::catalog::{BundledCatalog, CatalogError};
use betterlite_models::fetch_policy::client::CatalogClient;
use betterlite_models::fetch_policy::retry::CatalogSleeper;
use betterlite_models::fetch_policy::retry::JitterSource;
use betterlite_models::reload::CatalogService;
use betterlite_models::reload::FetchLimits;
use betterlite_models::reload::ReloadOutcome;
use betterlite_models::reload::RuntimeRegistrations;
use betterlite_models::source::{CatalogSnapshot, CatalogSource, CatalogStore};
use chrono::Utc;
use rand::rngs::{StdRng, SysError, SysRng};
use rand::{RngExt as _, SeedableRng as _};
use rust_decimal::Decimal;

use crate::reload_routes::ports::{CatalogReload, CatalogReloadFuture};

const JITTER_STEPS: u32 = 1_000_000;

pub type CostMapFuture<'call> = Pin<Box<dyn Future<Output = ReloadOutcome> + Send + 'call>>;
pub type BetaMatrixFuture<'call> = Pin<Box<dyn Future<Output = Arc<BetaMatrix>> + Send + 'call>>;

// what the checks reach outside this pod: the clock, the cost map fetch (B194) and the beta load (B959)
#[derive(Clone)]
pub struct ReloadSources {
    pub clock: Arc<dyn GatewayRequestClock>,
    pub cost_map: Arc<dyn ModelCostMapSource>,
    pub beta_headers: Arc<dyn BetaHeadersSource>,
}

pub trait ModelCostMapSource: Send + Sync {
    fn refetch_cost_map(&self) -> CostMapFuture<'_>;
}

pub trait BetaHeadersSource: Send + Sync {
    fn reload(&self) -> BetaMatrixFuture<'_>;
}

impl BetaHeadersSource for BetaConfigLoader {
    fn reload(&self) -> BetaMatrixFuture<'_> {
        Box::pin(Self::reload(self))
    }
}

pub trait JitterFactory: Send + Sync {
    type Jitter: JitterSource;

    fn create(&self) -> Self::Jitter;
}

pub struct CatalogServiceSource<F, C, S, Factory> {
    pub service: Arc<CatalogService<F>>,
    pub limits: FetchLimits,
    pub client: Arc<C>,
    pub sleeper: Arc<S>,
    pub jitter: Factory,
}

impl<F, C, S, Factory> ModelCostMapSource for CatalogServiceSource<F, C, S, Factory>
where
    F: Fn() -> Result<Vec<u8>, CatalogError> + Send + Sync,
    C: CatalogClient,
    S: CatalogSleeper,
    Factory: JitterFactory,
{
    fn refetch_cost_map(&self) -> CostMapFuture<'_> {
        Box::pin(async move {
            // B194 holds the jitter for &mut through every attempt of one fetch, so each poll builds its own
            let mut jitter = self.jitter.create();
            self.service
                .reload(
                    self.limits,
                    self.client.as_ref(),
                    self.sleeper.as_ref(),
                    &mut jitter,
                )
                .await
        })
    }
}

// the reload routes read and refetch the timer's own source, so a manual reload is the one LiteLLM singleton too
impl<F, C, S, Factory> CatalogReload for CatalogServiceSource<F, C, S, Factory>
where
    F: Fn() -> Result<Vec<u8>, CatalogError> + Send + Sync,
    C: CatalogClient,
    S: CatalogSleeper,
    Factory: JitterFactory,
{
    fn current(&self) -> Arc<CatalogSnapshot> {
        self.service.current.load()
    }

    fn reload(&self) -> CatalogReloadFuture<'_> {
        self.refetch_cost_map()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CatalogSourceError {
    #[error("the catalog fetch client could not be built: {source}")]
    Fetch {
        #[source]
        source: FetchError,
    },
    #[error("the catalog retry jitter could not be seeded: {source}")]
    Jitter {
        #[source]
        source: SysError,
    },
}

pub struct CatalogJitter {
    pub(crate) random: Mutex<StdRng>,
}

impl CatalogJitter {
    pub fn try_new() -> Result<Self, CatalogSourceError> {
        StdRng::try_from_rng(&mut SysRng)
            .map(|random| Self {
                random: Mutex::new(random),
            })
            .map_err(|source| CatalogSourceError::Jitter { source })
    }
}

pub struct CatalogJitterSource {
    random: StdRng,
}

impl JitterSource for CatalogJitterSource {
    fn unit_interval(&mut self) -> Decimal {
        let step = self.random.random_range(0_u32..JITTER_STEPS);
        Decimal::from(step)
            .checked_div(Decimal::from(JITTER_STEPS))
            .unwrap_or(Decimal::ZERO)
    }
}

impl JitterFactory for CatalogJitter {
    type Jitter = CatalogJitterSource;

    fn create(&self) -> CatalogJitterSource {
        let mut random = self.random.lock().unwrap_or_else(PoisonError::into_inner);
        CatalogJitterSource {
            random: random.fork(),
        }
    }
}

pub type HttpCatalogSource = CatalogServiceSource<
    fn() -> Result<Vec<u8>, CatalogError>,
    HttpFetch,
    TokioSleep,
    CatalogJitter,
>;

// the one way a pod's cost map source is built, for the lifespan's timer and routes and for the offline state
pub fn catalog_source(
    service: Arc<CatalogService>,
    trust: ProxyTrust,
    environment: &BTreeMap<String, String>,
) -> Result<HttpCatalogSource, CatalogSourceError> {
    let client = HttpFetch::new(trust, environment)
        .map_err(|source| CatalogSourceError::Fetch { source })?;
    Ok(CatalogServiceSource {
        service,
        limits: FetchLimits::default(),
        client: Arc::new(client),
        sleeper: Arc::new(TokioSleep),
        jitter: CatalogJitter::try_new()?,
    })
}

// the one cost map service a pod reloads into, over the store the executor, Shared and the requests hold, and the replay each swap runs, built the same way above and below the betterlite crate
#[must_use]
pub fn catalog_service(
    settings: &catalog_source::Settings,
    current: Arc<CatalogStore>,
    registrations: Arc<dyn RuntimeRegistrations>,
) -> Arc<CatalogService> {
    Arc::new(CatalogService {
        source: CatalogSource::from_settings(settings.local, &settings.url),
        bundled: Mutex::new(BundledCatalog::default()),
        clock: Arc::new(Utc::now),
        registrations,
        current,
    })
}
