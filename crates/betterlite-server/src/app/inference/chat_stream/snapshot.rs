use std::sync::{Arc, Mutex, PoisonError};

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;

use crate::sse_data_generator::types::{CollectedStream, StreamSnapshot};

// CustomStreamWrapper's chunks, messages and model, which the cleanup reads after the item stream is gone
#[derive(Clone, Default)]
pub(crate) struct ChunkLog {
    pub(crate) stream: Arc<Mutex<CollectedStream>>,
}

impl StreamSnapshot for ChunkLog {
    fn collected(&self) -> CollectedStream {
        self.stream
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

// CustomStreamWrapper keeps the messages when they are a list, and the model without its provider prefix
pub(super) fn chunk_log(data: &JsonObject, deployment: &ChatDeployment) -> ChunkLog {
    let messages = match data.get("messages") {
        Some(Json::List(messages)) => Some(messages.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_))
        | None => None,
    };
    let litellm_model = deployment.litellm_model.as_str();
    let model = litellm_model
        .split_once('/')
        .map_or(litellm_model, |(_, name)| name);
    ChunkLog {
        stream: Arc::new(Mutex::new(CollectedStream {
            chunks: Vec::new(),
            messages,
            model: Some(model.to_owned()),
        })),
    }
}
