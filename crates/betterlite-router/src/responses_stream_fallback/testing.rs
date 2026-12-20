use super::adoption::StreamItem;
use super::events::classify;
use super::ports::{FallbackLauncher, FallbackResponse, FallbackStream, PrimaryStream};
use crate::chat_stream_fallback::ports::{Launch, StreamFailure};
use async_trait::async_trait;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use betterlite_openai::stream::chunk::Chunk;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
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
    pub steps: VecDeque<Result<StreamItem, StreamFailure>>,
    pub collected: Vec<Chunk>,
    pub completed: Option<ResponsesAPIStreamingResponse>,
    pub log: CloseLog,
}
#[async_trait]
impl PrimaryStream for ScriptedPrimary {
    async fn next_item(&mut self) -> Result<Option<StreamItem>, StreamFailure> {
        match self.steps.pop_front() {
            Some(Ok(item)) => {
                if classify(&item.event).terminal {
                    self.completed = Some(item.event.clone());
                }
                Ok(Some(item))
            }
            Some(Err(failure)) => Err(failure),
            None => Ok(None),
        }
    }
    fn collected_chunks(&self) -> Vec<Chunk> {
        self.collected.clone()
    }
    fn completed_response(&self) -> Option<ResponsesAPIStreamingResponse> {
        self.completed.clone()
    }
    async fn close(&mut self) {
        self.log.record(String::from("primary"));
    }
}
pub struct ScriptedFallback {
    pub steps: VecDeque<Result<StreamItem, StreamFailure>>,
    pub hidden: JsonObject,
    pub log: CloseLog,
}
#[async_trait]
impl FallbackStream for ScriptedFallback {
    fn hidden_params(&self) -> JsonObject {
        self.hidden.clone()
    }
    async fn next_item(&mut self) -> Result<Option<StreamItem>, StreamFailure> {
        match self.steps.pop_front() {
            Some(Ok(item)) => Ok(Some(item)),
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
