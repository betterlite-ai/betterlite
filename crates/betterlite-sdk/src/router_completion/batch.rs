use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::support::set_hidden_param;
use super::types::{AsyncAnswer, RouterError, RouterStream};

pub(crate) const FASTEST_BATCH: &str = "fastest_response_batch_completion";

// result._hidden_params["fastest_response_batch_completion"] = True, on the response or on the live stream's params.
pub(crate) fn stamp_fastest(answer: AsyncAnswer) -> AsyncAnswer {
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
