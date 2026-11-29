use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use futures_util::StreamExt as _;
use futures_util::future::join_all;
use futures_util::stream::FuturesUnordered;

use super::RouterCompletion;
use super::support::{set_hidden_param, text_field};
use super::types::{AsyncAnswer, RouterError, RouterStream};
use crate::call_setup::RequestMap;

pub(crate) const FASTEST_BATCH: &str = "fastest_response_batch_completion";

impl RouterCompletion {
    // ast-grep-ignore: no-long-names
    pub async fn batch_one_model_multiple_requests(
        &self,
        request: &RequestMap,
    ) -> Result<Vec<Result<AsyncAnswer, RouterError>>, RouterError> {
        // Router.abatch_completion_one_model_multiple_requests: one acompletion per message list.
        let _model = text_field(request, "model")?;
        let Some(Json::List(batches)) = request.get("messages") else {
            return Err(RouterError::from(
                "the messages value must be a list of message lists",
            ));
        };
        let mut calls = Vec::with_capacity(batches.len());
        for messages in batches {
            let mut single = request.clone();
            single.insert(String::from("messages"), messages.clone());
            calls.push(async move { self.acompletion(single).await });
        }
        Ok(join_all(calls).await)
    }

    // Router.abatch_completion_fastest_response: the first model group to answer, the rest cancelled.
    pub async fn batch_fastest_response(
        &self,
        request: &RequestMap,
    ) -> Result<AsyncAnswer, RouterError> {
        let models = text_field(request, "model")?;
        let mut pending = FuturesUnordered::new();
        for model_name in models.split(',').map(str::trim) {
            let mut single = request.clone();
            single.insert(String::from("model"), Json::Text(model_name.to_owned()));
            let router = self.clone();
            pending.push(async move { router.acompletion(single).await });
        }
        while let Some(result) = pending.next().await {
            if let Ok(answer) = result {
                return Ok(stamp_fastest(answer));
            }
        }
        Err(RouterError::from("All tasks failed"))
    }
}

// result._hidden_params["fastest_response_batch_completion"] = True, on the response or on the live stream's params.
fn stamp_fastest(answer: AsyncAnswer) -> AsyncAnswer {
    match answer {
        AsyncAnswer::Response(mut body) => {
            set_hidden_param(&mut body, FASTEST_BATCH, Json::Bool(true));
            AsyncAnswer::Response(body)
        }
        AsyncAnswer::Stream(stream) => AsyncAnswer::Stream(Box::new(StampedStream { stream })),
    }
}

struct StampedStream {
    stream: Box<dyn RouterStream>,
}

#[async_trait]
impl RouterStream for StampedStream {
    async fn next_chunk(&mut self) -> Result<Option<Json>, RouterError> {
        self.stream.next_chunk().await
    }

    async fn close(&mut self) {
        self.stream.close().await;
    }

    fn hidden_params(&self) -> JsonObject {
        let mut hidden = self.stream.hidden_params();
        hidden.insert(String::from(FASTEST_BATCH), Json::Bool(true));
        hidden
    }
}
