mod tests;

use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_config::sections::mock_testing_params::Settings as MockTestingParams;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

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

// The branch reads only the route type and the mock opt-in, so a route without MessagesCallSteps reaches it too
pub async fn call_batch(
    route_type: &str,
    mock: MockTestingParams,
    source: &JsonMap,
    port: Option<&dyn BatchRouting>,
) -> Result<Option<BatchOutcome>, MessagesCallError> {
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
    if fastest_flag(data.get(FASTEST_RESPONSE))? {
        let winner = batch.fastest_response(data).await?;
        return Ok(Some(BatchOutcome::Fastest(Box::new(winner))));
    }
    // LiteLLM strips every name and keeps an empty one, whose call then fails in its slot
    let models = model
        .split(',')
        .map(|name| name.trim().to_owned())
        .collect();
    data.remove("model");
    let answers = batch.batch_completion(models, data).await?;
    Ok(Some(BatchOutcome::Answers(answers)))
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
        ) => Err(MessagesCallError::Call(Box::new(CallFailure {
            status: Some(400),
            message: format!("{FASTEST_RESPONSE} must be a boolean"),
            error_type: Some("invalid_request_error".to_owned()),
            param: Some(FASTEST_RESPONSE.to_owned()),
            headers: BTreeMap::new(),
            timeout: None,
            cooldown: None,
            provider_headers: None,
        }))),
    }
}
