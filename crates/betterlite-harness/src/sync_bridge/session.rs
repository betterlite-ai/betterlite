use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};

use rust_decimal::Decimal;

use crate::agent_api::run::RunSession as _;
use crate::events::RunResult;
use crate::handlers::BaseHarnessHandler;
use crate::sandbox::Sandbox;
use crate::session_runtime::AsyncSession;
use crate::session_runtime::endpoint::SessionEndpoints;
use crate::session_runtime::error::SessionRuntimeError;
use crate::state::State;
use crate::sync_bridge::error::SyncBridgeError;
use crate::sync_bridge::runtime::{SyncRuntime, ensure_sync_context};
use crate::sync_bridge::stream::{SyncEventStream, start_stream};
use crate::types::{JsonObject, Usage};

// clippy's type_complexity threshold rejects the session slot spelled out in these signatures
pub(super) type SessionSlot<T> = Arc<Mutex<Option<Box<T>>>>;

pub struct SyncSession<S, H, E>
where
    S: Sandbox + Clone,
    H: BaseHarnessHandler,
    E: SessionEndpoints,
{
    pub(super) runtime: Arc<SyncRuntime>,
    pub(super) session_id: String,
    pub(super) slot: SessionSlot<AsyncSession<S, H, E>>,
}

fn lock_slot<T>(slot: &SessionSlot<T>) -> MutexGuard<'_, Option<Box<T>>> {
    match slot.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

// ast-grep-ignore: no-one-line-functions
pub(super) fn take_session<S, H, E>(
    slot: &SessionSlot<AsyncSession<S, H, E>>,
) -> Result<Box<AsyncSession<S, H, E>>, SyncBridgeError>
where
    S: Sandbox + Clone,
    H: BaseHarnessHandler,
    E: SessionEndpoints,
{
    lock_slot(slot).take().ok_or(SyncBridgeError::TurnRunning)
}

// ast-grep-ignore: no-one-line-functions
pub(super) fn store_session<S, H, E>(
    slot: &SessionSlot<AsyncSession<S, H, E>>,
    session: Box<AsyncSession<S, H, E>>,
) where
    S: Sandbox + Clone,
    H: BaseHarnessHandler,
    E: SessionEndpoints,
{
    *lock_slot(slot) = Some(session);
}

impl<S, H, E> SyncSession<S, H, E>
where
    S: Sandbox + Clone + Send + 'static,
    H: BaseHarnessHandler + Send + 'static,
    E: SessionEndpoints + Send + 'static,
    <E as SessionEndpoints>::Running: 'static,
{
    #[must_use]
    // ast-grep-ignore: no-one-line-functions
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    fn call<T, W, F>(&self, name: &'static str, work: W) -> Result<T, SyncBridgeError>
    where
        W: FnOnce(Box<AsyncSession<S, H, E>>) -> F + Send + 'static,
        F: Future<Output = (Box<AsyncSession<S, H, E>>, T)> + Send + 'static,
        T: Send + 'static,
    {
        ensure_sync_context(name)?;
        let session = take_session(&self.slot)?;
        let slot = Arc::clone(&self.slot);
        self.runtime.run(name, async move {
            let (returned, output) = work(session).await;
            store_session(&slot, returned);
            output
        })
    }

    fn read<T, F>(&self, inspect: F) -> Result<T, SyncBridgeError>
    where
        F: FnOnce(&AsyncSession<S, H, E>) -> T,
    {
        let guard = lock_slot(&self.slot);
        let Some(session) = guard.as_ref() else {
            return Err(SyncBridgeError::TurnRunning);
        };
        let value = inspect(session);
        drop(guard);
        Ok(value)
    }

    pub fn start(&self) -> Result<(), SyncBridgeError> {
        let outcome = self.call("session", |mut session| async move {
            let outcome = session.start().await;
            (session, outcome)
        })?;
        outcome.map_err(SyncBridgeError::Session)
    }

    pub fn run(&self, prompt: String) -> Result<RunResult, SyncBridgeError> {
        let outcome = self.call("run", |mut session| async move {
            let outcome = session.arun(prompt).await;
            (session, outcome)
        })?;
        outcome.map_err(SyncBridgeError::Run)
    }

    pub fn stream(&self, prompt: String) -> Result<SyncEventStream, SyncBridgeError> {
        let session = take_session(&self.slot)?;
        Ok(start_stream(
            &self.runtime,
            session,
            prompt,
            false,
            Arc::clone(&self.slot),
        ))
    }

    pub fn close(&self) -> Result<(), SyncBridgeError> {
        self.call("close", |mut session| async move {
            session.close().await;
            (session, ())
        })
    }

    pub fn detach(&self) -> Result<State, SyncBridgeError> {
        self.call("detach", |mut session| async move {
            let state = session.detach().await;
            (session, state)
        })
    }

    pub fn stop(&self) -> Result<State, SyncBridgeError> {
        self.call("stop", |mut session| async move {
            let state = session.stop().await;
            (session, state)
        })
    }

    pub fn history(&self) -> Result<Vec<JsonObject>, SyncBridgeError> {
        let outcome = self.call("history", |mut session| async move {
            let outcome = session.history().await;
            (session, outcome)
        })?;
        outcome.map_err(SyncBridgeError::Session)
    }

    // ast-grep-ignore: no-one-line-functions - read holds the slot lock, so its lines can't move to each caller
    pub fn cost(&self) -> Result<Decimal, SyncBridgeError> {
        self.read(AsyncSession::cost)
    }

    // ast-grep-ignore: no-padded-one-line-functions - read holds the slot lock, so its lines can't move to each caller
    pub fn usage(&self) -> Result<Usage, SyncBridgeError> {
        let usage = self.read(AsyncSession::usage)?;
        usage.map_err(|source| SyncBridgeError::Session(SessionRuntimeError::Harness(source)))
    }

    // ast-grep-ignore: no-one-line-functions - read holds the slot lock, so its lines can't move to each caller
    pub fn results(&self) -> Result<Vec<RunResult>, SyncBridgeError> {
        self.read(|session| session.results.clone())
    }
}
