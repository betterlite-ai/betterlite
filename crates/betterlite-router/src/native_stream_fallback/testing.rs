use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_models::model_registration::JsonObject;

use super::ports::{FallbackLauncher, FallbackResponse, FallbackStream, PrimaryStream};
use crate::chat_stream_fallback::ports::{Launch, StreamFailure};

#[derive(Clone)]
pub struct Log<T>(Arc<Mutex<Vec<T>>>);

impl<T> Default for Log<T> {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Vec::new())))
    }
}

impl<T: Clone> Log<T> {
    #[must_use]
    pub fn entries(&self) -> Vec<T> {
        self.0
            .lock()
            .map_or_else(|_| Vec::new(), |guard| guard.clone())
    }

    fn record(&self, value: T) {
        if let Ok(mut guard) = self.0.lock() {
            guard.push(value);
        }
    }
}

pub type CloseLog = Log<String>;
pub type LaunchLog = Log<Launch>;

pub struct ScriptedPrimary {
    pub steps: VecDeque<Result<Vec<u8>, StreamFailure>>,
    pub model: String,
    pub log: CloseLog,
}

#[async_trait]
impl PrimaryStream for ScriptedPrimary {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, StreamFailure> {
        match self.steps.pop_front() {
            Some(Ok(chunk)) => Ok(Some(chunk)),
            Some(Err(failure)) => Err(failure),
            None => Ok(None),
        }
    }

    fn model(&self) -> Option<String> {
        Some(self.model.clone())
    }

    async fn close(&mut self) {
        self.log.record(String::from("primary"));
    }
}

pub struct ScriptedFallback {
    pub steps: VecDeque<Result<Vec<u8>, StreamFailure>>,
    pub model: String,
    pub hidden: JsonObject,
    pub log: CloseLog,
}

#[async_trait]
impl FallbackStream for ScriptedFallback {
    fn model(&self) -> Option<String> {
        Some(self.model.clone())
    }

    fn hidden_params(&self) -> JsonObject {
        self.hidden.clone()
    }

    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, StreamFailure> {
        match self.steps.pop_front() {
            Some(Ok(chunk)) => Ok(Some(chunk)),
            Some(Err(failure)) => Err(failure),
            None => Ok(None),
        }
    }

    async fn close(&mut self) {
        self.log.record(String::from("fallback"));
    }
}

pub struct ScriptedLauncher {
    pub responses: VecDeque<Result<FallbackResponse, StreamFailure>>,
    pub exhausted: StreamFailure,
    pub log: LaunchLog,
}

#[async_trait]
impl FallbackLauncher for ScriptedLauncher {
    async fn launch(&mut self, launch: Launch) -> Result<FallbackResponse, StreamFailure> {
        self.log.record(launch);
        match self.responses.pop_front() {
            Some(response) => response,
            None => Err(self.exhausted.clone()),
        }
    }
}
