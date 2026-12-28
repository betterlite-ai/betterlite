use async_trait::async_trait;
use betterlite_models::decisions::{Extra, Json};
use betterlite_sdk::router_completion::types::AttemptScope;
use betterlite_sdk::router_single_calls::{AsyncCall, CallResult, RouterSingleCalls};

#[async_trait]
pub trait RoutedEmbeddings: Send + Sync {
    async fn embed(&self, model: &str, input: Json, fields: Extra) -> CallResult;
}

#[async_trait]
impl RoutedEmbeddings for RouterSingleCalls {
    async fn embed(&self, model: &str, input: Json, fields: Extra) -> CallResult {
        self.async_call(
            model,
            AsyncCall::Embedding(input),
            fields,
            &AttemptScope::default(),
        )
        .await
    }
}
