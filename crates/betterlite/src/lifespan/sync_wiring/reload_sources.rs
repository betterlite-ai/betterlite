use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::types::Config;
use betterlite_core::api::anthropic_beta_config::BetaConfigLoader;
use betterlite_core::model_catalog_fetch::{FetchError, HttpFetch, TokioSleep};
use betterlite_db::gateway_request_tracking::SystemClock;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::fetch_policy::retry::JitterSource;
use betterlite_models::reload::{CatalogService, FetchLimits};
use betterlite_provider::anthropic_dispatch::gateway::runtime::beta_config;
use betterlite_server_ops::periodic_reloads::sources::{
    CatalogServiceSource, JitterFactory, ReloadSources, catalog_service,
};
use rand::rngs::{StdRng, SysError, SysRng};
use rand::{RngExt as _, SeedableRng as _};
use rust_decimal::Decimal;

const JITTER_STEPS: u32 = 1_000_000;

pub struct ReloadSourceInputs<'inputs> {
    pub config: &'inputs Config,
    pub environment: &'inputs BTreeMap<String, String>,
    pub client: &'inputs ProxiedClient,
}

pub struct ReloadBuild {
    pub sources: ReloadSources,
    pub cost_map: Arc<CatalogService>,
    pub beta_headers: Arc<BetaConfigLoader>,
}

#[derive(Debug, thiserror::Error)]
pub enum ReloadSourcesError {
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
    random: Mutex<StdRng>,
}

impl CatalogJitter {
    pub fn try_new() -> Result<Self, ReloadSourcesError> {
        StdRng::try_from_rng(&mut SysRng)
            .map(|random| Self {
                random: Mutex::new(random),
            })
            .map_err(|source| ReloadSourcesError::Jitter { source })
    }

    #[cfg(test)]
    fn from_seed(seed: u64) -> Self {
        Self {
            random: Mutex::new(StdRng::seed_from_u64(seed)),
        }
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

#[must_use]
pub fn reload_sources(inputs: ReloadSourceInputs<'_>) -> Result<ReloadBuild, ReloadSourcesError> {
    let cost_map = catalog_service(&inputs.config.sections.catalog_source);
    let beta_headers = Arc::new(beta_config(inputs.config, inputs.client));
    let client = Arc::new(
        HttpFetch::new(inputs.environment)
            .map_err(|source| ReloadSourcesError::Fetch { source })?,
    );
    let sleeper = Arc::new(TokioSleep);
    let jitter = CatalogJitter::try_new()?;
    let cost_map_source = CatalogServiceSource {
        service: Arc::clone(&cost_map),
        limits: FetchLimits::default(),
        client,
        sleeper,
        jitter,
    };
    let sources = ReloadSources {
        clock: Arc::new(SystemClock),
        cost_map: Arc::new(cost_map_source),
        beta_headers: Arc::clone(&beta_headers),
    };
    Ok(ReloadBuild {
        sources,
        cost_map,
        beta_headers,
    })
}

mod tests;
