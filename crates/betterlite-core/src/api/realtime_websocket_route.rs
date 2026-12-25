use std::error::Error as StdError;
use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use indexmap::IndexMap;
use lru::LruCache;
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use url::form_urlencoded;

use crate::api::realtime_connect::{GUARDRAILS_KEY, QUERY_MODEL_KEY};
use crate::api::realtime_contracts::close::{realtime_error_event, websocket_close_reason};
use crate::api::realtime_contracts::error::{RealtimeContractError, WebSocketError};
use crate::api::realtime_contracts::transport::{ClientWebSocket, WebSocketScope};

pub const TRANSCRIPTION_DEFAULT_MODEL: &str = "gpt-realtime-whisper";
pub const MODEL_REQUIRED_REASON: &str = "model query parameter is required";
pub const PRE_CALL_REASON: &str = "Pre-call error";
const TRANSCRIPTION_INTENT: &str = "transcription";
const INTENT_KEY: &str = "intent";
const PROTOCOL_HEADER: &str = "sec-websocket-protocol";
const POLICY_CLOSE_CODE: u16 = 1008;
const ERROR_CLOSE_CODE: u16 = 1011;
const DENIAL_REASON_CHARS: usize = 120;
const INTERNAL_REASON: &str = "Internal server error";
// the cached function's two arguments, absent and empty kept apart
type TemplateKey = (Option<String>, Option<String>);

const QUERY_TEMPLATE_CAPACITY: NonZeroUsize = match NonZeroUsize::new(1000) {
    Some(capacity) => capacity,
    None => NonZeroUsize::MIN,
};

// the three query values the endpoint binds; FastAPI keeps the last value of a repeated key and drops every other key
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RealtimeQuery {
    pub model: Option<String>,
    pub intent: Option<String>,
    pub guardrails: Option<String>,
}

impl RealtimeQuery {
    #[must_use]
    pub fn parse(query: &str) -> Self {
        let mut parsed = Self::default();
        for (name, value) in form_urlencoded::parse(query.as_bytes()) {
            let slot = match &*name {
                QUERY_MODEL_KEY => &mut parsed.model,
                INTENT_KEY => &mut parsed.intent,
                GUARDRAILS_KEY => &mut parsed.guardrails,
                _ => continue,
            };
            *slot = Some(value.into_owned());
        }
        parsed
    }

    // the model authorization and the pre-call body use; only a transcription intent stands in for an absent one
    #[must_use]
    pub fn route_model(&self) -> Option<&str> {
        self.model.as_deref().or_else(|| {
            (self.intent.as_deref() == Some(TRANSCRIPTION_INTENT))
                .then_some(TRANSCRIPTION_DEFAULT_MODEL)
        })
    }

    // data[guardrails]: a nonempty value splits on commas into trimmed names, so a value of only commas and spaces is []
    #[must_use]
    pub fn guardrail_names(&self) -> Option<Vec<String>> {
        let value = self.guardrails.as_deref().filter(|text| !text.is_empty())?;
        let names = value
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty());
        Some(names.map(str::to_owned).collect())
    }
}

// accept echoes the first nonempty trimmed offer of the first protocol header, a credential token included
#[must_use]
pub fn selected_subprotocol(scope: &WebSocketScope) -> Option<&str> {
    let header = scope
        .headers
        .iter()
        .find(|header| header.0.eq_ignore_ascii_case(PROTOCOL_HEADER))?;
    header
        .1
        .split(',')
        .map(str::trim)
        .find(|token| !token.is_empty())
}

// _realtime_query_params_template's lru_cache: 1000 model and intent pairs, and every connection gets its own copy
#[derive(Debug)]
pub struct QueryTemplates {
    entries: Mutex<LruCache<TemplateKey, IndexMap<String, String>>>,
}

impl QueryTemplates {
    // only the explicit model and intent go upstream, model first; None leaves a key out and "" keeps it
    #[must_use]
    pub fn projection(
        &self,
        model: Option<&str>,
        intent: Option<&str>,
    ) -> IndexMap<String, String> {
        let key = (model.map(str::to_owned), intent.map(str::to_owned));
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(cached) = entries.get(&key) {
            return cached.clone();
        }
        let mut params = IndexMap::new();
        if let Some(value) = model {
            params.insert(QUERY_MODEL_KEY.to_owned(), value.to_owned());
        }
        if let Some(value) = intent {
            params.insert(INTENT_KEY.to_owned(), value.to_owned());
        }
        entries.put(key, params.clone());
        params
    }
}

impl Default for QueryTemplates {
    fn default() -> Self {
        Self {
            entries: Mutex::new(LruCache::new(QUERY_TEMPLATE_CAPACITY)),
        }
    }
}

// _release_realtime_budget_reservation and _release_realtime_max_parallel_slot for the key the handshake authenticated
#[async_trait]
pub trait SessionReleases: Send + Sync {
    type Error: StdError + Send + Sync + 'static;

    async fn release_budget(&self) -> Result<(), Self::Error>;

    async fn release_parallel(&self) -> Result<(), Self::Error>;
}

// _reject_realtime_session's callers: a missing or denied model closes before accept, a failed pre-call after it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection<'failure> {
    ModelMissing,
    ModelDenied { message: &'failure str },
    PreCall { message: &'failure str },
}

#[derive(Debug, Error)]
pub enum RejectError<Release>
where
    Release: StdError + 'static,
{
    #[error("the rejected realtime session's budget reservation was not released: {source}")]
    Budget {
        #[source]
        source: Release,
    },
    #[error("the rejected realtime session's parallel request slot was not released: {source}")]
    Parallel {
        #[source]
        source: Release,
    },
    #[error("the rejected realtime session did not close: {source}")]
    Close {
        #[source]
        source: WebSocketError,
    },
}

// the close is attempted first and both releases run after it, budget before parallel, even when the close failed
pub async fn reject_session<Socket, Releases>(
    socket: &mut Socket,
    releases: &Releases,
    rejection: Rejection<'_>,
) -> Result<(), RejectError<Releases::Error>>
where
    Socket: ClientWebSocket + ?Sized,
    Releases: SessionReleases + ?Sized,
{
    let (code, reason) = match rejection {
        Rejection::ModelMissing => (POLICY_CLOSE_CODE, MODEL_REQUIRED_REASON.to_owned()),
        Rejection::ModelDenied { message } => (
            POLICY_CLOSE_CODE,
            message.chars().take(DENIAL_REASON_CHARS).collect(),
        ),
        Rejection::PreCall { message } => {
            if let Err(error) = notify(socket, message, "guardrail_error").await {
                tracing::debug!(%error, "Could not send realtime pre-call error event to client; closing anyway");
            }
            (ERROR_CLOSE_CODE, PRE_CALL_REASON.to_owned())
        }
    };
    let closed = socket.close(code, Some(&reason)).await;
    releases
        .release_budget()
        .await
        .map_err(|source| RejectError::Budget { source })?;
    releases
        .release_parallel()
        .await
        .map_err(|source| RejectError::Parallel { source })?;
    closed.map_err(|source| RejectError::Close { source })
}

#[derive(Debug, Error)]
pub enum PreCallCancelled<Release>
where
    Release: StdError + 'static,
{
    #[error("the realtime pre-call was cancelled")]
    Cancelled,
    #[error("the cancelled realtime pre-call's parallel request slot was not released: {source}")]
    Parallel {
        #[source]
        source: Release,
    },
}

// the pre-call's BaseException branch: a cancelled pre-call frees only the parallel slot and hands the cancellation on
pub async fn pre_call_or_cancelled<Call, Releases>(
    pre_call: Call,
    cancellation: &CancellationToken,
    releases: &Releases,
) -> Result<Call::Output, PreCallCancelled<Releases::Error>>
where
    Call: Future,
    Releases: SessionReleases + ?Sized,
{
    tokio::select! {
        biased;
        output = pre_call => Ok(output),
        () = cancellation.cancelled() => {
            releases
                .release_parallel()
                .await
                .map_err(|source| PreCallCancelled::Parallel { source })?;
            Err(PreCallCancelled::Cancelled)
        }
    }
}

// the except branch for every upstream failure but a refused handshake: the redacted text as server_error, then 1011
pub async fn close_after_internal_failure<Socket>(socket: &mut Socket, redacted: &str)
where
    Socket: ClientWebSocket + ?Sized,
{
    if let Err(error) = notify(socket, redacted, "server_error").await {
        tracing::debug!(%error, "Could not send realtime error event to client; closing anyway");
    }
    let reason = websocket_close_reason(redacted, INTERNAL_REASON);
    if let Err(error) = socket.close(ERROR_CLOSE_CODE, Some(&reason)).await {
        tracing::debug!(%error, "Could not close realtime client websocket; it is already gone");
    }
}

// a dead client must not skip the close that follows, so each caller logs a failed notice at debug and closes anyway
async fn notify<Socket>(
    socket: &mut Socket,
    message: &str,
    error_type: &str,
) -> Result<(), RealtimeContractError>
where
    Socket: ClientWebSocket + ?Sized,
{
    let event = realtime_error_event(message, error_type)?;
    socket
        .send_text(&event)
        .await
        .map_err(RealtimeContractError::Socket)
}

// the two keys the session's logging object recorded, read truthy as LiteLLM's finally reads them
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionLogged {
    pub success: bool,
    pub failure: bool,
}

// a logged success settled both resources and a logged failure released the slot, so finally frees only what is left
pub async fn release_after_session<Releases>(
    releases: &Releases,
    logged: SessionLogged,
) -> Result<(), Releases::Error>
where
    Releases: SessionReleases + ?Sized,
{
    if logged.success {
        return Ok(());
    }
    releases.release_budget().await?;
    if !logged.failure {
        releases.release_parallel().await?;
    }
    Ok(())
}

mod tests;
