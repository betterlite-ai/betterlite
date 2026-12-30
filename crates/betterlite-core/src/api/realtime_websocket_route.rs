mod tests;

use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::{Mutex, PoisonError};

use betterlite_models::decisions::Json;
use betterlite_redact::secret::Redactor;
use indexmap::IndexMap;
use lru::LruCache;
use url::form_urlencoded;

use super::realtime_contracts::close::{
    CloseFrame, close_after_handshake_refusal, realtime_error_event, websocket_close_reason,
};
use super::realtime_contracts::transport::ClientWebSocket;
use super::realtime_ephemeral_ids::session::DEFAULT_TRANSCRIPTION_MODEL;

type Pair = (Option<String>, Option<String>);
type Params = IndexMap<String, String>;

#[derive(Default)]
pub struct Query {
    pair: Pair,
    guardrails: Option<String>,
}

impl Query {
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        let mut query = Self::default();
        for (name, value) in form_urlencoded::parse(raw.as_bytes()) {
            match name.as_ref() {
                "model" => query.pair.0 = Some(value.into_owned()),
                "intent" => query.pair.1 = Some(value.into_owned()),
                "guardrails" => query.guardrails = Some(value.into_owned()),
                _ => {}
            }
        }
        query
    }

    pub fn take_guardrails(&mut self) -> Option<Vec<String>> {
        let raw = self.guardrails.take().filter(|value| !value.is_empty())?;
        let names = raw
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty());
        Some(names.map(str::to_owned).collect())
    }

    pub fn model(&self) -> Result<&str, CloseFrame> {
        self.pair
            .0
            .as_deref()
            .or_else(|| {
                (self.pair.1.as_deref() == Some("transcription"))
                    .then_some(DEFAULT_TRANSCRIPTION_MODEL)
            })
            .ok_or_else(|| CloseFrame {
                code: 1008,
                reason: "model query parameter is required".to_owned(),
            })
    }
}

pub struct Templates(Mutex<LruCache<Pair, Params>>);

impl Default for Templates {
    fn default() -> Self {
        let capacity = NonZeroUsize::new(1000).unwrap_or(NonZeroUsize::MIN);
        Self(Mutex::new(LruCache::new(capacity)))
    }
}

impl Templates {
    #[must_use]
    pub fn project(&self, query: &Query) -> Params {
        let mut cache = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        cache
            .get_or_insert_with_key(query.pair.clone(), |(model, intent)| {
                [("model", model), ("intent", intent)]
                    .into_iter()
                    .filter_map(|(name, value)| Some((name.to_owned(), value.clone()?)))
                    .collect()
            })
            .clone()
    }
}

pub enum Failure<'call> {
    Guardrail(&'call str),
    Refused(u16),
    Internal(&'call str, Option<&'call Redactor>),
}

impl Failure<'_> {
    pub async fn notify(self, socket: &mut dyn ClientWebSocket) {
        let (kind, message, reason) = match self {
            Self::Refused(status) => {
                tracing::error!(status, "Upstream realtime handshake refused");
                if let Err(error) = close_after_handshake_refusal(socket, status).await {
                    tracing::debug!(%error,"Could not close realtime client");
                }
                return;
            }
            Self::Guardrail(error) => {
                tracing::error!("Realtime pre-call error");
                (
                    "guardrail_error",
                    error.to_owned(),
                    "Pre-call error".to_owned(),
                )
            }
            Self::Internal(error, redactor) => {
                tracing::error!("Realtime server error");
                let text =
                    redactor.map_or_else(|| error.to_owned(), |active| active.redact_string(error));
                let reason = websocket_close_reason(&text, "Internal server error");
                ("server_error", text, reason)
            }
        };
        send_error(socket, kind, &message).await;
        if let Err(error) = socket.close(1011, Some(&reason)).await {
            tracing::debug!(%error, "Could not close realtime client");
        }
    }
}

async fn send_error(socket: &mut dyn ClientWebSocket, kind: &str, message: &str) {
    match realtime_error_event(message, kind) {
        Ok(event) => {
            if let Err(error) = socket.send_text(&event).await {
                tracing::debug!(%error,kind,"Failed to send realtime error event, closing anyway");
            }
        }
        Err(error) => tracing::debug!(%error,"Failed to encode realtime error event"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cleanup {
    Cancelled,
    Unlogged,
    FailureLogged,
    SuccessLogged,
}

impl Cleanup {
    #[must_use]
    pub fn logged(success: Option<Json>, failure: Option<Json>) -> Self {
        match (success, failure) {
            (Some(Json::Bool(true)), _) => Self::SuccessLogged,
            (_, Some(Json::Bool(true))) => Self::FailureLogged,
            _ => Self::Unlogged,
        }
    }

    pub async fn run<Budget, Parallel, Error>(
        self,
        budget: Budget,
        parallel: Parallel,
    ) -> Result<(), Error>
    where
        Budget: Future<Output = Result<(), Error>>,
        Parallel: Future<Output = Result<(), Error>>,
    {
        match self {
            Self::SuccessLogged => Ok(()),
            Self::Cancelled => parallel.await,
            Self::FailureLogged => budget.await,
            Self::Unlogged => {
                budget.await?;
                parallel.await
            }
        }
    }
}
