mod failed;
pub(crate) mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_policy::response_retrieval::PolicyRouterView as _;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_completion::types::{AsyncAnswer, AttemptScope, RouterError};
use betterlite_sdk::router_single_calls::BatchAnswers as RouterAnswers;
use tokio_util::task::TaskTracker;

use self::failed::failed_item;
use super::completion::completion_outcome;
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

// The router's two batch calls for one request, each attempt with the request's logging object and key
pub struct RouterBatch {
    pub calls: Arc<RouterCalls>,
    pub scope: AttemptScope,
    pub views: Arc<RouterViews>,
    pub tasks: TaskTracker,
    pub redactor: Arc<Redactor>,
}

#[async_trait]
impl BatchRouting for RouterBatch {
    async fn fastest_response(&self, data: JsonMap) -> Result<MessagesOutcome, MessagesCallError> {
        let request: RequestMap = converted(data).map_err(|class| class_failure(&class))?;
        let scope = &self.scope;
        let fastest = self.calls.completion.batch_fastest_response(
            &request,
            scope.logging.as_ref(),
            scope.caller.as_deref(),
        );
        let answer = Box::pin(fastest).await.map_err(router_failure)?;
        let mut outcome = completion_outcome(answer, &self.tasks, &self.redactor)?;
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
            .abatch_completion(&models, messages, &request, &self.scope);
        match Box::pin(batch).await.map_err(generic_failure)? {
            RouterAnswers::Single(items) => Ok(BatchAnswers::Single(self.batch_items(items)?)),
            RouterAnswers::Grouped(lists) => {
                let mut grouped = Vec::with_capacity(lists.len());
                for list in lists {
                    grouped.push(self.batch_items(list)?);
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

impl RouterBatch {
    // The list keeps a failed call in its slot, as _async_completion_no_exceptions returns the exception
    fn batch_items(
        &self,
        items: Vec<Result<AsyncAnswer, RouterError>>,
    ) -> Result<Vec<BatchAnswer>, MessagesCallError> {
        let mut answers = Vec::with_capacity(items.len());
        for item in items {
            let answer = match item {
                Ok(answered) => {
                    BatchAnswer::Answer(completion_outcome(answered, &self.tasks, &self.redactor)?)
                }
                Err(error) => BatchAnswer::Failed(
                    failed_item(&error, &self.redactor)
                        .map_err(|source| class_failure(&plain_error(&source.to_string())))?,
                ),
            };
            answers.push(answer);
        }
        Ok(answers)
    }
}
