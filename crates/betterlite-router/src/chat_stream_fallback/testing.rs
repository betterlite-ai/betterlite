use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::model_registration::JsonObject;

use super::adoption::StreamItem;
use super::ports::{
    DeploymentHold, FallbackLauncher, FallbackResponse, FallbackStream, Launch, PrimaryStream,
    StreamFailure,
};

// One close log the scripted streams and the slot share, so a test sees the order cleanup ran in.
#[derive(Clone, Default)]
pub struct CloseLog(Arc<Mutex<Vec<String>>>);

impl CloseLog {
    #[must_use]
    pub fn entries(&self) -> Vec<String> {
        match self.0.lock() {
            Ok(guard) => guard.clone(),
            Err(_) => Vec::new(),
        }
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
        match self.0.lock() {
            Ok(guard) => guard.clone(),
            Err(_) => Vec::new(),
        }
    }

    fn record(&self, launch: Launch) {
        if let Ok(mut guard) = self.0.lock() {
            guard.push(launch);
        }
    }
}

// The first attempt's provider stream: each step yields its item, fails, or, once the script is spent, ends.
pub struct ScriptedPrimary {
    pub steps: VecDeque<Result<StreamItem, StreamFailure>>,
    pub log: CloseLog,
}

#[async_trait]
impl PrimaryStream for ScriptedPrimary {
    async fn next_item(&mut self) -> Result<Option<StreamItem>, StreamFailure> {
        match self.steps.pop_front() {
            Some(Ok(item)) => Ok(Some(item)),
            Some(Err(failure)) => Err(failure),
            None => Ok(None),
        }
    }

    async fn close(&mut self) {
        self.log.record("primary");
    }
}

// The replacement stream, with the hidden params and headers the wrapper adopts and at most one late repoint.
pub struct ScriptedFallback {
    pub steps: VecDeque<Result<StreamItem, StreamFailure>>,
    pub hidden: JsonObject,
    pub headers: Option<AdditionalHeaders>,
    pub repoint: Option<(JsonObject, Option<AdditionalHeaders>)>,
    pub log: CloseLog,
}

#[async_trait]
impl FallbackStream for ScriptedFallback {
    fn hidden_params(&self) -> JsonObject {
        self.hidden.clone()
    }

    fn response_headers(&self) -> Option<AdditionalHeaders> {
        self.headers.clone()
    }

    async fn next_item(&mut self) -> Result<Option<StreamItem>, StreamFailure> {
        match self.steps.pop_front() {
            Some(Ok(item)) => {
                if let Some((hidden, headers)) = self.repoint.take() {
                    self.hidden = hidden;
                    self.headers = headers;
                }
                Ok(Some(item))
            }
            Some(Err(failure)) => Err(failure),
            None => Ok(None),
        }
    }

    async fn close(&mut self) {
        self.log.record("fallback");
    }
}

// The deployment slot the attempt holds: releasing it appends the entry anyio's AsyncExitStack would.
pub struct ScriptedHold {
    pub log: CloseLog,
}

impl DeploymentHold for ScriptedHold {
    fn release(self: Box<Self>) {
        self.log.record("slot");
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
