use async_trait::async_trait;
use thiserror::Error;

use crate::api::responses_poll_state::access::{PollAccess, PollDenial};
use crate::api::responses_poll_state::error::PollingError;
use crate::api::responses_poll_state::record::PolledResponse;
use crate::api::responses_poll_state::store::ResponsePollingStore;

pub const GET_CACHE_DETAIL: &str = "Redis cache not configured. Polling requires Redis.";
pub const MUTATION_CACHE_DETAIL: &str = "Redis cache not configured.";
pub const DELETE_FAILED_DETAIL: &str = "Failed to delete polling response";
pub const CANCEL_FAILED_DETAIL: &str = "Failed to cancel polling response";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollingRoute {
    Get,
    Delete,
    Cancel,
}

impl PollingRoute {
    #[must_use]
    pub const fn cache_detail(self) -> &'static str {
        match self {
            Self::Get => GET_CACHE_DETAIL,
            Self::Delete | Self::Cancel => MUTATION_CACHE_DETAIL,
        }
    }

    #[must_use]
    pub fn missing_detail(self, response_id: &str) -> String {
        match self {
            Self::Get => format!("Polling response {response_id} not found or expired"),
            Self::Delete | Self::Cancel => {
                format!("Polling response {response_id} not found")
            }
        }
    }

    #[must_use]
    pub const fn mutation_failed_detail(self) -> Option<&'static str> {
        match self {
            Self::Get => None,
            Self::Delete => Some(DELETE_FAILED_DETAIL),
            Self::Cancel => Some(CANCEL_FAILED_DETAIL),
        }
    }
}

// the route-level store: a cache read failure answers as a missing state, as B935's handler does, while a
// cancel only reports cache trouble the way the write does, as success with a vanished reread
#[async_trait]
pub trait PollingRouteStore: Send + Sync {
    fn cache_configured(&self) -> bool;

    async fn read(
        &self,
        polling_id: &str,
        access: PollAccess<'_>,
    ) -> Result<Option<PolledResponse>, PollingError>;

    async fn delete(&self, polling_id: &str) -> Result<bool, PollingError>;

    async fn cancel(&self, polling_id: &str, access: PollAccess<'_>) -> Result<bool, PollingError>;
}

#[async_trait]
impl PollingRouteStore for ResponsePollingStore {
    fn cache_configured(&self) -> bool {
        self.cache.is_some()
    }

    async fn read(
        &self,
        polling_id: &str,
        access: PollAccess<'_>,
    ) -> Result<Option<PolledResponse>, PollingError> {
        match self.get_state(polling_id, access).await {
            Ok(Some(state)) if state.is_empty() => Ok(None),
            Ok(state) => Ok(state),
            // async_get_cache answers None when Redis raises, so the route sees an absent state
            Err(PollingError::Cache(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn delete(&self, polling_id: &str) -> Result<bool, PollingError> {
        self.delete_polling(polling_id).await
    }

    async fn cancel(&self, polling_id: &str, access: PollAccess<'_>) -> Result<bool, PollingError> {
        match self.cancel_polling(polling_id, access).await {
            // async_set_cache and async_get_cache swallow their exceptions inside update_state
            Ok(flag) => Ok(flag),
            Err(PollingError::Cache(_)) => Ok(true),
            Err(error) => Err(error),
        }
    }
}

#[derive(Debug, Error)]
pub enum PollingRouteError {
    #[error("{detail}")]
    CacheUnavailable { detail: &'static str },
    #[error("{detail}")]
    NotFound { detail: String },
    #[error("{detail}")]
    MutationFailed { detail: &'static str },
    #[error(transparent)]
    Forbidden(#[from] PollDenial),
    #[error(transparent)]
    Store(PollingError),
}

impl From<PollingError> for PollingRouteError {
    fn from(source: PollingError) -> Self {
        match source {
            PollingError::Forbidden(denial) => Self::Forbidden(denial),
            error
            @ (PollingError::Cache(_) | PollingError::Decode(_) | PollingError::Encode(_)) => {
                Self::Store(error)
            }
        }
    }
}

impl PollingRouteError {
    #[must_use]
    pub const fn status_code(&self) -> u16 {
        match self {
            Self::CacheUnavailable { .. } | Self::MutationFailed { .. } | Self::Store(_) => 500,
            Self::NotFound { .. } => 404,
            Self::Forbidden(_) => 403,
        }
    }

    #[must_use]
    pub fn detail(&self) -> String {
        match self {
            Self::CacheUnavailable { detail } | Self::MutationFailed { detail } => {
                (*detail).to_owned()
            }
            Self::NotFound { detail } => detail.clone(),
            Self::Forbidden(denial) => denial.to_string(),
            Self::Store(error) => error.to_string(),
        }
    }
}

pub async fn get_polled(
    store: &dyn PollingRouteStore,
    polling_id: &str,
    access: PollAccess<'_>,
) -> Result<PolledResponse, PollingRouteError> {
    let route = PollingRoute::Get;
    if !store.cache_configured() {
        return Err(PollingRouteError::CacheUnavailable {
            detail: route.cache_detail(),
        });
    }
    match store.read(polling_id, access).await? {
        Some(state) => Ok(state),
        None => Err(PollingRouteError::NotFound {
            detail: route.missing_detail(polling_id),
        }),
    }
}

pub async fn delete_polled(
    store: &dyn PollingRouteStore,
    polling_id: &str,
    access: PollAccess<'_>,
) -> Result<(), PollingRouteError> {
    let route = PollingRoute::Delete;
    if !store.cache_configured() {
        return Err(PollingRouteError::CacheUnavailable {
            detail: route.cache_detail(),
        });
    }
    if store.read(polling_id, access).await?.is_none() {
        return Err(PollingRouteError::NotFound {
            detail: route.missing_detail(polling_id),
        });
    }
    if !store.delete(polling_id).await? {
        return Err(PollingRouteError::MutationFailed {
            detail: DELETE_FAILED_DETAIL,
        });
    }
    Ok(())
}

pub async fn cancel_polled(
    store: &dyn PollingRouteStore,
    polling_id: &str,
    access: PollAccess<'_>,
) -> Result<Option<PolledResponse>, PollingRouteError> {
    let route = PollingRoute::Cancel;
    if !store.cache_configured() {
        return Err(PollingRouteError::CacheUnavailable {
            detail: route.cache_detail(),
        });
    }
    if store.read(polling_id, access).await?.is_none() {
        return Err(PollingRouteError::NotFound {
            detail: route.missing_detail(polling_id),
        });
    }
    if !store.cancel(polling_id, access).await? {
        return Err(PollingRouteError::MutationFailed {
            detail: CANCEL_FAILED_DETAIL,
        });
    }
    // a cache that lost the record between the write and this read answers JSON null
    Ok(store.read(polling_id, access).await?)
}
