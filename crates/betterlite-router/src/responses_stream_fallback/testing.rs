use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use betterlite_openai::stream::chunk::Chunk;

use crate::chat_stream_fallback::ports::{Launch, StreamFailure};

use super::adoption::StreamItem;
use super::events;
use super::ports::{FallbackLauncher, FallbackResponse, FallbackStream, PrimaryStream};

// One close log the scripted streams share, so a test sees the order cleanup ran in.
#[derive(Clone, Default)]
pub struct CloseLog(Arc<Mutex<Vec<String>>>);

impl CloseLog {
    #[must_use]
    pub fn entries(&self) -> Vec<String> {
        self.0
            .lock()
            .map_or_else(|_| Vec::new(), |guard| guard.clone())
    }

    fn record(&self, name: &str) {
        if let Ok(mut guard) = self.0.lock() {
            guard.push(name.to_owned());
        }
    }
}

// Every Launch the service handed the fallback walk, in order.
#[derive(Clone, Default)]
pub struct LaunchLog(Arc<Mutex<Vec<Launch>>>);

impl LaunchLog {
    #[must_use]
    pub fn entries(&self) -> Vec<Launch> {
        self.0
            .lock()
            .map_or_else(|_| Vec::new(), |guard| guard.clone())
    }

    fn record(&self, launch: Launch) {
        if let Ok(mut guard) = self.0.lock() {
            guard.push(launch);
        }
    }
}

// The first attempt's iterator: each step yields its event, fails, or, once the script is spent, ends.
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
                if events::is_terminal(&item.event) {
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
        self.log.record("primary");
    }
}

// The replacement stream, with the hidden params the wrapper adopts when it takes over.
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
        self.log.record("fallback");
    }
}

// The fallback walk's launcher: records every request, hands back the scripted response, then the supplied failure.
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
