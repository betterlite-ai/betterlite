mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::envelope::WireField;
use betterlite_error::error::class_message;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_policy::response_retrieval::PolicyRouterView as _;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_completion::types::AsyncAnswer;
use betterlite_sdk::router_single_calls::BatchAnswers as RouterAnswers;

use super::completion::router_answer;
use super::failure::{class_failure, generic_failure, router_failure};
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::RouterCalls;
use crate::messages_call::MessagesCallError;
use crate::messages_call::batch::{BatchAnswer, BatchAnswers, BatchRouting};
use crate::messages_call::outcome::MessagesOutcome;
use crate::router_views::RouterViews;

const MESSAGES: &str = "messages";
const MODEL_ID: &str = "model_id";
const ADDITIONAL_HEADERS: &str = "additional_headers";
const MODEL_GROUP: &str = "x-litellm-model-group";

// The router's two batch calls for one request; abatch_completion has no logging parameter, so only the fastest call gets the handle
pub struct RouterBatch {
    pub calls: Arc<RouterCalls>,
    pub logging: Option<LoggingHandle>,
    pub views: Arc<RouterViews>,
}

#[async_trait]
impl BatchRouting for RouterBatch {
    async fn fastest_response(&self, data: JsonMap) -> Result<MessagesOutcome, MessagesCallError> {
        let request: RequestMap = converted(data).map_err(|class| class_failure(&class))?;
        let fastest =
            self.calls
                .completion
                .batch_fastest_response(&request, self.logging.as_ref(), None);
        let answer = Box::pin(fastest).await.map_err(router_failure)?;
        let mut outcome = router_answer(answer).await?;
        let (MessagesOutcome::Message { hidden, .. } | MessagesOutcome::Stream { hidden, .. }) =
            &mut outcome;
        stamp_group(hidden, &self.views);
        Ok(outcome)
    }

    // abatch_completion(models=models, **data) takes messages apart from the rest of the data
    async fn batch_completion(
        &self,
        models: Vec<String>,
        mut data: JsonMap,
    ) -> Result<BatchAnswers, MessagesCallError> {
        let messages: Json =
            converted(data.remove(MESSAGES)).map_err(|class| class_failure(&class))?;
        let request: RequestMap = converted(data).map_err(|class| class_failure(&class))?;
        let batch = self
            .calls
            .single
            .abatch_completion(&models, messages, &request);
        match Box::pin(batch).await.map_err(generic_failure)? {
            RouterAnswers::Single(items) => Ok(BatchAnswers::Single(batch_items(items).await?)),
            RouterAnswers::Grouped(lists) => {
                let mut grouped = Vec::with_capacity(lists.len());
                for list in lists {
                    grouped.push(batch_items(list).await?);
                }
                Ok(BatchAnswers::Grouped(grouped))
            }
        }
    }
}

// Router.make_call stamps the group a call ran on, which the SDK's acompletion leaves out, so the winner's group comes from its deployment id
fn stamp_group(hidden: &mut JsonMap, views: &RouterViews) {
    let group = hidden
        .get(MODEL_ID)
        .and_then(JsonValue::as_str)
        .and_then(|model_id| views.current()?.deployment_model_name(model_id));
    let Some(winner) = group else {
        return;
    };
    let headers = hidden
        .entry(ADDITIONAL_HEADERS)
        .or_insert_with(|| JsonValue::Object(JsonMap::new()));
    if let JsonValue::Object(fields) = headers {
        fields.insert(MODEL_GROUP.to_owned(), JsonValue::String(winner));
    }
}

// The list keeps a failed call in its slot, as _async_completion_no_exceptions returns the exception
async fn batch_items(
    items: Vec<Result<AsyncAnswer, GenericError>>,
) -> Result<Vec<BatchAnswer>, MessagesCallError> {
    let mut answers = Vec::with_capacity(items.len());
    for item in items {
        let answer = match item {
            Ok(answered) => BatchAnswer::Answer(router_answer(answered).await?),
            Err(error) => BatchAnswer::Failed(failed_item(&error)),
        };
        answers.push(answer);
    }
    Ok(answers)
}

// jsonable_encoder's vars() of the exception: LiteLLM's and openai's APIError attributes, without httpx's response and request objects
fn failed_item(error: &GenericError) -> JsonMap {
    let class = error.class();
    let metadata = class.metadata();
    let retry = metadata.retry;
    let fields = [
        ("status_code", JsonValue::from(metadata.status_code)),
        ("message", JsonValue::String(class_message(&class))),
        (
            "model",
            metadata.model.map_or(JsonValue::Null, JsonValue::String),
        ),
        (
            "llm_provider",
            metadata.provider.map_or(JsonValue::Null, JsonValue::String),
        ),
        ("litellm_debug_info", JsonValue::Null),
        (
            "max_retries",
            retry.max_retries.map_or(JsonValue::Null, JsonValue::from),
        ),
        (
            "num_retries",
            retry.num_retries.map_or(JsonValue::Null, JsonValue::from),
        ),
        ("body", JsonValue::Null),
        (
            "code",
            metadata
                .openai_code
                .map_or(JsonValue::Null, JsonValue::String),
        ),
        ("request_id", JsonValue::Null),
    ];
    let mut item: JsonMap = fields
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect();
    for (name, field) in [("param", metadata.param), ("type", metadata.error_type)] {
        let value = match field {
            WireField::Text(text) => JsonValue::String(text),
            WireField::Null => JsonValue::Null,
            // an attribute the exception never set is no key of vars()
            WireField::Missing(_) => continue,
        };
        item.insert(name.to_owned(), value);
    }
    // the router stamps the deployment it picked on the exception it raises
    if let GenericError::Failed(failure) = error
        && let Some(deployment) = &failure.failed_deployment_id
    {
        item.insert(
            "failed_deployment_id".to_owned(),
            JsonValue::String(deployment.clone()),
        );
    }
    item
}
