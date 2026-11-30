use betterlite_models::decisions::Json;
use futures_util::future::join_all;

use super::support::generic_from_router;
use super::{BatchAnswers, MESSAGES, MODEL, RouterSingleCalls};
use crate::call_setup::RequestMap;
use crate::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use crate::router_completion::types::{AsyncAnswer, RouterError};

impl RouterSingleCalls {
    // Router.abatch_completion: one acompletion per model, or one per (message list, model) pair.
    pub async fn abatch_completion(
        &self,
        models: &[String],
        messages: Json,
        request: RequestMap,
    ) -> Result<BatchAnswers, GenericError> {
        match message_lists(messages)? {
            MessageLists::Single(items) => {
                let answers = single_calls(self, models, &items, &request).await;
                let mapped = answers
                    .into_iter()
                    .map(|answer| answer.map_err(|error| generic_from_router(error, None)))
                    .collect();
                Ok(BatchAnswers::Single(mapped))
            }
            MessageLists::Grouped(lists) => {
                let pairs = grouped_calls(self, models, &lists, &request).await;
                let mapped = pairs
                    .into_iter()
                    .map(|(answer, index)| {
                        (
                            answer.map_err(|error| generic_from_router(error, None)),
                            index,
                        )
                    })
                    .collect();
                Ok(BatchAnswers::Grouped(regroup(lists.len(), mapped)))
            }
        }
    }
}

// The two shapes Router.abatch_completion tells apart, an empty list counting as both.
enum MessageLists {
    Single(Vec<Json>),
    Grouped(Vec<Json>),
}

fn message_lists(messages: Json) -> Result<MessageLists, GenericError> {
    let Json::List(items) = messages else {
        return Err(wrong_messages());
    };
    if items.iter().all(|item| matches!(item, Json::Object(_))) {
        return Ok(MessageLists::Single(items));
    }
    if items.iter().all(|item| matches!(item, Json::List(_))) {
        return Ok(MessageLists::Grouped(items));
    }
    Err(wrong_messages())
}

async fn single_calls(
    calls: &RouterSingleCalls,
    models: &[String],
    messages: &[Json],
    request: &RequestMap,
) -> Vec<Result<AsyncAnswer, RouterError>> {
    let mut pending = Vec::with_capacity(models.len());
    for model in models {
        let mut single = request.clone();
        single.insert(String::from(MODEL), Json::Text(model.clone()));
        single.insert(String::from(MESSAGES), Json::List(messages.to_vec()));
        pending.push(async move { calls.acompletion(single).await });
    }
    join_all(pending).await
}

async fn grouped_calls(
    calls: &RouterSingleCalls,
    models: &[String],
    lists: &[Json],
    request: &RequestMap,
) -> Vec<(Result<AsyncAnswer, RouterError>, Option<usize>)> {
    let capacity = lists.len().saturating_mul(models.len());
    let mut pending = Vec::with_capacity(capacity);
    for (index, messages) in lists.iter().enumerate() {
        for model in models {
            let mut single = request.clone();
            single.insert(String::from(MODEL), Json::Text(model.clone()));
            single.insert(String::from(MESSAGES), messages.clone());
            pending.push(async move { (calls.acompletion(single).await, Some(index)) });
        }
    }
    join_all(pending).await
}

// final_responses[response[1]].append(response[0]), with an answer that lost its index in the first list, as LiteLLM's isinstance(response, tuple) check does.
pub(crate) fn regroup(
    count: usize,
    answers: Vec<(Result<AsyncAnswer, GenericError>, Option<usize>)>,
) -> Vec<Vec<Result<AsyncAnswer, GenericError>>> {
    let mut grouped = Vec::with_capacity(count);
    grouped.resize_with(count, Vec::new);
    for (answer, index) in answers {
        let position = match index {
            Some(position) if position < count => position,
            None | Some(_) => 0,
        };
        if let Some(list) = grouped.get_mut(position) {
            list.push(answer);
        }
    }
    grouped
}

fn wrong_messages() -> GenericError {
    GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Argument {
            key: String::from(MESSAGES),
            expected: "a list of messages or a list of message lists",
        },
        failed_deployment_id: None,
        retry_skip_deployment_id: None,
    }))
}
