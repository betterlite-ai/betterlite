use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use secrecy::SecretString;

use super::clock::ReconnectClock;
use super::engine::{EngineState, ReconnectEngine};
use super::lock::TokioLock;
use super::policy::AuthReconnect;
use super::probe::{WriterProbeError, writer_is_read_only, writer_select_one};
use super::request::{ReconnectHistory, ReconnectRequest};
use super::settings::ReconnectSettings;
use super::stale::StaleReadEngine;
use crate::database_refresh::generation::Observation;
use crate::database_refresh::handle::PoolFuture;
use crate::database_refresh::native::{NativePool, NativePoolError};
use crate::database_refresh::native_recreate::NativePoolRecreate as _;
use crate::database_replica::availability::Availability;
use crate::database_replica::lifecycle::recreate_after_writer;

mod ports;
mod tests;

// the reader's credential source lives in a crate betterlite-db cannot name, so its cause travels behind one handle
#[derive(Debug, Clone, thiserror::Error)]
#[error(transparent)]
pub struct ReaderRecreateFailure {
    pub source: Arc<dyn Error + Send + Sync>,
}

pub trait ReaderRecreate: Send + Sync {
    fn recreate(&self) -> PoolFuture<'_, (), ReaderRecreateFailure>;
}

#[derive(Debug, thiserror::Error)]
pub enum ServingEngineError {
    #[error("the writer probe failed")]
    Probe {
        #[source]
        source: WriterProbeError,
    },
    #[error("the serving pool could not be recreated")]
    Recreate {
        #[source]
        source: NativePoolError,
    },
}

pub struct ServingEngine {
    pub pool: Arc<NativePool>,
    pub availability: Arc<Availability>,
    pub reader: Option<Arc<dyn ReaderRecreate>>,
}

impl ReconnectEngine for ServingEngine {
    type Handle = NativePool;
    type Error = ServingEngineError;

    fn writer(&self) -> Observation<NativePool> {
        let state = self.pool.observe();
        Observation {
            generation: state.generation,
            handle: Some(Arc::clone(&self.pool)),
            connected: state.connected,
        }
    }

    // every writer recreate that goes through also recreates the reader, so the writer generation is the one a stale read compares
    fn read_target(&self) -> Observation<NativePool> {
        self.writer()
    }

    // a native pool has no engine process, so only the escalation flag takes the heavy path
    fn engine_state(&self) -> EngineState {
        EngineState::Unknown
    }

    fn recreate(
        &self,
        _url: &SecretString,
        expected_generation: Option<u64>,
    ) -> PoolFuture<'_, bool, ServingEngineError> {
        Box::pin(async move {
            let Some(hold) = self.pool.acquire_recreate_gate(None).await else {
                return Ok(false);
            };
            let recreated = self.pool.recreate_locked(expected_generation).await;
            drop(hold);
            if !recreated.map_err(|source| ServingEngineError::Recreate { source })? {
                return Ok(false);
            }
            self.availability
                .writer_unavailable
                .store(false, Ordering::SeqCst);
            if let Some(reader) = &self.reader {
                recreate_after_writer(&self.availability, reader.recreate()).await;
            }
            Ok(true)
        })
    }

    fn writer_read_only(&self) -> PoolFuture<'_, bool, ServingEngineError> {
        Box::pin(async move {
            writer_is_read_only(self.pool.observe().pool)
                .await
                .map_err(|source| ServingEngineError::Probe { source })
        })
    }

    fn writer_select_one(&self) -> PoolFuture<'_, (), ServingEngineError> {
        Box::pin(async move {
            writer_select_one(self.pool.observe().pool)
                .await
                .map_err(|source| ServingEngineError::Probe { source })
        })
    }

    fn mark_writer_recovered(&self) {
        self.availability
            .writer_unavailable
            .store(false, Ordering::SeqCst);
    }

    fn reap(&self) {}

    fn cleanup_watcher(&self) {}

    fn rearm_watcher(&self) -> PoolFuture<'_, (), ServingEngineError> {
        Box::pin(async { Ok(()) })
    }
}

pub struct ServingReconnect {
    pub policy: AuthReconnect<ServingEngine, Arc<dyn ReconnectClock>>,
    pub settings: ReconnectSettings,
    pub url: Option<SecretString>,
}

impl ServingReconnect {
    #[must_use]
    pub fn new(
        engine: ServingEngine,
        settings: ReconnectSettings,
        clock: Arc<dyn ReconnectClock>,
        url: Option<SecretString>,
    ) -> Self {
        Self {
            policy: AuthReconnect::new(
                engine,
                settings,
                clock,
                TokioLock::default(),
                ReconnectHistory::default(),
            ),
            settings,
            url,
        }
    }

    // every caller's request reaches the policy with the startup URL, so a cached-plan request without one still recreates
    #[must_use]
    pub async fn attempt_with_url(
        &self,
        request: &ReconnectRequest<'_>,
        stale: Option<&StaleReadEngine<NativePool>>,
    ) -> bool {
        let filled = ReconnectRequest {
            reason: request.reason,
            force: request.force,
            force_recreate: request.force_recreate,
            timeout: request.timeout,
            lock_timeout: request.lock_timeout,
            database_url: self.url.as_ref(),
        };
        self.policy.attempt_db_reconnect(&filled, stale).await
    }
}
