use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};

use crate::catalog::{BundledCatalog, CatalogError, ModelCatalog, UnknownFields};
use crate::fetch_policy::client::{CatalogClient, CatalogRequest};
use crate::fetch_policy::encoding::{DecodeError, decode_json_bytes};
use crate::fetch_policy::integrity::{IntegrityError, IntegrityPolicy, validate_model_cost_map};
use crate::fetch_policy::outcome::{FetchResult, FetchedCatalog, Unavailable};
use crate::fetch_policy::retry::{CatalogSleeper, JitterSource, fetch_with_retry};
use crate::model_metadata_resolution::names::{ModelCostMap, ModelCostMapError};
use crate::reload::{
    AdoptionFailure, BackgroundRetry, CatalogService, FetchLimits, NoRuntimeRegistrations,
    ReloadOutcome, RetryOutcome,
};
use crate::source::{CatalogProvenance, CatalogSnapshot, SourceKind};

#[derive(Debug, thiserror::Error)]
pub(crate) enum AdoptionError {
    #[error("model cost map from {url} failed integrity validation")]
    Integrity {
        url: String,
        #[source]
        source: IntegrityError,
    },
    #[error("model cost map from {url} is not valid JSON")]
    Encoding {
        url: String,
        #[source]
        source: DecodeError,
    },
    #[error("model cost map from {url} failed to load: {source}")]
    Load {
        url: String,
        #[source]
        source: AdoptionFailure,
    },
    #[error("model cost map from {url} failed to load its raw entries: {source}")]
    CostMap {
        url: String,
        #[source]
        source: ModelCostMapError,
    },
}

pub(crate) struct ReloadFetch<'fetch, C, S, J> {
    pub(crate) limits: FetchLimits,
    pub(crate) client: &'fetch C,
    pub(crate) sleeper: &'fetch S,
    pub(crate) jitter: &'fetch mut J,
}

impl<C, S, J> BackgroundRetry<C, S, J>
where
    C: CatalogClient,
    S: CatalogSleeper,
    J: JitterSource,
{
    pub async fn run<F>(self, service: Arc<CatalogService<F>>) -> RetryOutcome
    where
        F: Fn() -> Result<Vec<u8>, CatalogError> + Send + Sync + 'static,
    {
        // The retry policy finishes with a synchronous adoption. Stage that result privately
        // so backoff, fetching and validation all finish before we wait for deployment sync.
        let staging = CatalogService {
            source: service.source.clone(),
            current: Arc::default(),
            clock: Arc::clone(&service.clock),
            bundled: Mutex::new(BundledCatalog {
                asset: BundledCatalog::default().asset,
                cached: Some(service.bundled_catalog()),
            }),
            registrations: Arc::new(NoRuntimeRegistrations),
        };
        let RetryOutcome::Adopted(snapshot) = self.0.run(Arc::new(staging)).await else {
            return RetryOutcome::Kept;
        };
        match service.reload_snapshot(snapshot).await {
            ReloadOutcome::Reloaded(snapshot) => RetryOutcome::Adopted(snapshot),
            ReloadOutcome::Unavailable(failure) => {
                tracing::warn!(reason = %failure.reason, "could not publish the retried catalog");
                RetryOutcome::Kept
            }
        }
    }
}

pub(crate) async fn reload_remote<F, C, S, J>(
    service: &CatalogService<F>,
    url: &str,
    fetch: ReloadFetch<'_, C, S, J>,
) -> ReloadOutcome
where
    F: Fn() -> Result<Vec<u8>, CatalogError> + Send + Sync,
    C: CatalogClient,
    S: CatalogSleeper,
    J: JitterSource,
{
    let request = CatalogRequest {
        url: url.to_owned(),
        timeout: fetch.limits.timeout,
    };
    let result = fetch_with_retry(
        &request,
        fetch.limits.max_attempts,
        fetch.client,
        fetch.sleeper,
        fetch.jitter,
    )
    .await;
    match result {
        FetchResult::Unavailable(unavailable) => {
            tracing::warn!(
                url = %request.url,
                reason = %unavailable.reason,
                "model cost map reload failed; keeping the loaded map"
            );
            ReloadOutcome::Unavailable(unavailable)
        }
        FetchResult::Reloaded(fetched) => adopt_or_keep(service, &request.url, &fetched).await,
    }
}

async fn adopt_or_keep<F>(
    service: &CatalogService<F>,
    url: &str,
    fetched: &FetchedCatalog,
) -> ReloadOutcome
where
    F: Fn() -> Result<Vec<u8>, CatalogError> + Send + Sync,
{
    match prepare(service, url, fetched, (service.clock)()) {
        Ok(snapshot) => service.reload_snapshot(snapshot).await,
        Err(error) => {
            tracing::warn!(
                url = %url,
                %error,
                "model cost map reload was not adopted; keeping the loaded map"
            );
            ReloadOutcome::Unavailable(Unavailable {
                reason: error.to_string(),
            })
        }
    }
}

pub(crate) fn adopt<F>(
    service: &CatalogService<F>,
    url: &str,
    fetched: &FetchedCatalog,
    loaded_at: DateTime<Utc>,
) -> Result<Arc<CatalogSnapshot>, AdoptionError>
where
    F: Fn() -> Result<Vec<u8>, CatalogError> + Send + Sync,
{
    let snapshot = prepare(service, url, fetched, loaded_at)?;
    service
        .try_publish(snapshot)
        .map_err(|source| AdoptionError::Load {
            url: url.to_owned(),
            source,
        })
}

fn prepare<F>(
    service: &CatalogService<F>,
    url: &str,
    fetched: &FetchedCatalog,
    loaded_at: DateTime<Utc>,
) -> Result<Arc<CatalogSnapshot>, AdoptionError>
where
    F: Fn() -> Result<Vec<u8>, CatalogError> + Send + Sync,
{
    let backup = service.bundled_catalog().entries.len();
    validate_model_cost_map(&fetched.models, backup, IntegrityPolicy::default()).map_err(
        |source| AdoptionError::Integrity {
            url: url.to_owned(),
            source,
        },
    )?;
    let text = decode_json_bytes(&fetched.body).map_err(|source| AdoptionError::Encoding {
        url: url.to_owned(),
        source,
    })?;
    let parsed = ModelCatalog::parse(text.as_bytes(), UnknownFields::Warn).map_err(|source| {
        AdoptionError::Load {
            url: url.to_owned(),
            source: AdoptionFailure::from(source),
        }
    })?;
    let cost_map =
        ModelCostMap::parse(text.as_bytes()).map_err(|source| AdoptionError::CostMap {
            url: url.to_owned(),
            source,
        })?;
    log_unknown_fields(url, &parsed);
    Ok(Arc::new(CatalogSnapshot {
        catalog: Arc::new(parsed),
        cost_map: Arc::new(cost_map),
        provenance: remote_provenance(url, fetched, loaded_at),
    }))
}

fn remote_provenance(
    url: &str,
    fetched: &FetchedCatalog,
    loaded_at: DateTime<Utc>,
) -> CatalogProvenance {
    CatalogProvenance {
        kind: SourceKind::Remote,
        url: Some(url.to_owned()),
        is_env_forced: false,
        fallback_reason: None,
        loaded_at: Some(loaded_at),
        source_revision: Some(fetched.revision.clone()),
        etag: fetched.etag.clone(),
    }
}

fn log_unknown_fields(url: &str, catalog: &ModelCatalog) {
    for path in &catalog.warnings {
        tracing::warn!(
            url = %url,
            field = %path,
            "unknown field in the fetched model catalog; ignoring it"
        );
    }
}
