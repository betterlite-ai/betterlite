use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;

use crate::completion::RagCompletion;

// The completion target behind both router legs: litellm's own call, with _hidden_params added.
pub(crate) struct RouterTarget {
    completion: RagCompletion,
}

impl RouterTarget {
    pub(crate) fn new(completion: RagCompletion) -> Self {
        Self { completion }
    }
}

#[async_trait]
impl CallTarget for RouterTarget {
    fn name(&self) -> &str {
        "acompletion"
    }

    async fn call(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        let hidden = hidden_params_from(&request);
        let outcome = self.completion.call(request, logging).await?;
        Ok(with_hidden(outcome, hidden))
    }

    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        self.call(request, logging).await
    }
}

// CustomStreamWrapper.__init__'s seed, read from the deployment kwargs the clients step stamped.
pub(crate) fn hidden_params_from(request: &RequestMap) -> JsonObject {
    let mut hidden = JsonObject::new();
    let id = match request.get("model_info") {
        Some(Json::Object(fields)) => fields.get("id").cloned().unwrap_or(Json::Null),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            Json::Null
        }
    };
    let api_base = request.get("api_base").cloned().unwrap_or(Json::Null);
    hidden.insert(String::from("model_id"), id);
    hidden.insert(String::from("api_base"), api_base);
    hidden.insert(
        String::from("additional_headers"),
        Json::Object(JsonObject::new()),
    );
    hidden
}

fn with_hidden(outcome: CallOutcome, hidden: JsonObject) -> CallOutcome {
    match outcome {
        CallOutcome::Response(mut body) => {
            set_hidden(&mut body, &hidden);
            CallOutcome::Response(body)
        }
        CallOutcome::ChatStream(stream) => CallOutcome::ChatStream(stream),
        CallOutcome::ResponsesStream(mut body) => {
            set_hidden(&mut body, &hidden);
            CallOutcome::ResponsesStream(body)
        }
    }
}

pub(crate) fn set_hidden(body: &mut Json, hidden: &JsonObject) {
    let Json::Object(fields) = body else {
        return;
    };
    let entry = fields
        .entry(String::from("_hidden_params"))
        .or_insert_with(|| Json::Object(JsonObject::new()));
    if let Json::Object(existing) = entry {
        for (key, value) in hidden {
            existing.entry(key.clone()).or_insert_with(|| value.clone());
        }
    } else {
        *entry = Json::Object(hidden.clone());
    }
}
