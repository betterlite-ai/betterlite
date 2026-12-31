mod tests;

use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_config::sections::mock_testing_params::Settings as MockTestingParams;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::completion_call::target::MAX_MODEL_LIST_DEPLOYMENTS;

use super::outcome::MessagesOutcome;
use super::steps::shared_steps;
use super::{CallFailure, MessagesCallError};

// route_request sends only this route type down the comma-separated model branch
const BATCH_ROUTE_TYPE: &str = "acompletion";
const FASTEST_RESPONSE: &str = "fastest_response";

// The router's abatch_completion_fastest_response and abatch_completion
#[async_trait]
pub trait BatchRouting: Send + Sync {
    async fn fastest_response(&self, data: JsonMap) -> Result<MessagesOutcome, MessagesCallError>;

    async fn batch_completion(
        &self,
        models: Vec<String>,
        data: JsonMap,
    ) -> Result<BatchAnswers, MessagesCallError>;
}

pub enum BatchAnswer {
    Answer(MessagesOutcome),
    Failed(JsonMap),
}

// abatch_completion answers one item per model, or one list of them per message list
pub enum BatchAnswers {
    Single(Vec<BatchAnswer>),
    Grouped(Vec<Vec<BatchAnswer>>),
}

pub enum BatchOutcome {
    // boxed, since a bare MessagesOutcome is over three times a list and variant_size_differences is denied
    Fastest(Box<MessagesOutcome>),
    Answers(BatchAnswers),
}

// route_request's branch up to the router call, which a route awaits beside its during-call hook
pub struct BatchCall<'port> {
    port: &'port dyn BatchRouting,
    data: JsonMap,
    // None for fastest_response, which keeps model whole; the split names otherwise
    models: Option<Vec<String>>,
}

impl BatchCall<'_> {
    pub async fn run(self) -> Result<BatchOutcome, MessagesCallError> {
        match self.models {
            None => {
                let winner = self.port.fastest_response(self.data).await?;
                Ok(BatchOutcome::Fastest(Box::new(winner)))
            }
            Some(models) => {
                let answers = self.port.batch_completion(models, self.data).await?;
                Ok(BatchOutcome::Answers(answers))
            }
        }
    }
}

// The branch reads only the route type and the mock opt-in, so a route without MessagesCallSteps reaches it too
pub async fn call_batch(
    route_type: &str,
    mock: MockTestingParams,
    source: &JsonMap,
    port: Option<&dyn BatchRouting>,
) -> Result<Option<BatchOutcome>, MessagesCallError> {
    match batch_call(route_type, mock, source, port)? {
        Some(planned) => planned.run().await.map(Some),
        None => Ok(None),
    }
}

// Ok(None) leaves the request to the rest of route_request; the shared steps run only on the branch
pub fn batch_call<'port>(
    route_type: &str,
    mock: MockTestingParams,
    source: &JsonMap,
    port: Option<&'port dyn BatchRouting>,
) -> Result<Option<BatchCall<'port>>, MessagesCallError> {
    let Some(batch) = port.filter(|_| route_type == BATCH_ROUTE_TYPE) else {
        return Ok(None);
    };
    let Some(model) = source
        .get("model")
        .and_then(JsonValue::as_str)
        .filter(|name| name.contains(','))
    else {
        return Ok(None);
    };
    // the api_key or api_base branch comes first in route_request and wins over the batch one
    if source.contains_key("api_key") || source.contains_key("api_base") {
        return Ok(None);
    }
    let mut data = shared_steps(route_type, source, mock.allowed)?;
    let fastest = fastest_flag(data.get(FASTEST_RESPONSE))?;
    let lists = if fastest { 1 } else { message_lists(&data) };
    // the names are counted before any is copied, so a refused fan-out allocates none
    bounded(model.split(',').count().saturating_mul(lists))?;
    let names = if fastest {
        None
    } else {
        data.remove("model");
        // LiteLLM strips every name and keeps an empty one, whose call then fails in its slot
        Some(
            model
                .split(',')
                .map(|name| name.trim().to_owned())
                .collect(),
        )
    };
    Ok(Some(BatchCall {
        port: batch,
        data,
        models: names,
    }))
}

// abatch_completion runs one call per message list and model, and only a list of lists is more than one
fn message_lists(data: &JsonMap) -> usize {
    match data.get("messages") {
        Some(JsonValue::Array(items))
            if !items.is_empty() && items.iter().all(JsonValue::is_array) =>
        {
            items.len()
        }
        Some(_) | None => 1,
    }
}

// betterlite caps one request's fan-out at the SDK's model_list limit, where LiteLLM starts every call it is asked for
fn bounded(calls: usize) -> Result<(), MessagesCallError> {
    if calls <= MAX_MODEL_LIST_DEPLOYMENTS {
        return Ok(());
    }
    Err(invalid(
        format!(
            "the request asks for {calls} batch calls; the maximum is {MAX_MODEL_LIST_DEPLOYMENTS}"
        ),
        "model",
    ))
}

// LiteLLM reads the flag for truthiness; a value other than a bool or null is refused by name
fn fastest_flag(value: Option<&JsonValue>) -> Result<bool, MessagesCallError> {
    match value {
        Some(JsonValue::Bool(flag)) => Ok(*flag),
        None | Some(JsonValue::Null) => Ok(false),
        Some(
            JsonValue::Number(_)
            | JsonValue::String(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_),
        ) => Err(invalid(
            format!("{FASTEST_RESPONSE} must be a boolean"),
            FASTEST_RESPONSE,
        )),
    }
}

fn invalid(message: String, param: &str) -> MessagesCallError {
    MessagesCallError::Call(Box::new(CallFailure {
        status: Some(400),
        message,
        error_type: Some("invalid_request_error".to_owned()),
        param: Some(param.to_owned()),
        headers: BTreeMap::new(),
        timeout: None,
        cooldown: None,
        provider_headers: None,
    }))
}
