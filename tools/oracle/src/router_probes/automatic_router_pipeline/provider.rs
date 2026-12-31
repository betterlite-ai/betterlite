use std::future::pending;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;
use betterlite_router::classifier_verdict::response_format::TierClassificationFormat;
use betterlite_router::llm_classifier::call::{
    ClassifierCall, ClassifierCallError, ClassifierCompletion, ClassifierReply,
};
use betterlite_router::router_predicates::JsonMap;
use serde::Serialize;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize)]
pub(super) struct Recorded {
    model: String,
    messages: Vec<ChatMessage>,
    response_format: TierClassificationFormat,
    timeout: f64,
    metadata: JsonMap,
    proxy_server_request: Json,
    turn_off_message_logging: Option<bool>,
    session: JsonMap,
}

pub(super) struct Provider {
    pub(super) sent: Mutex<Vec<Recorded>>,
    pub(super) cancel: Option<CancellationToken>,
}

#[async_trait]
impl ClassifierCompletion for Provider {
    async fn complete(
        &self,
        call: &ClassifierCall,
    ) -> Result<ClassifierReply, ClassifierCallError> {
        let first = {
            let mut sent = self.sent.lock().unwrap_or_else(PoisonError::into_inner);
            sent.push(Recorded {
                model: call.model.clone(),
                messages: call.messages.clone(),
                response_format: call.response_format.clone(),
                timeout: call.timeout.as_secs_f64(),
                metadata: call.metadata.clone(),
                proxy_server_request: call.proxy_server_request.clone(),
                turn_off_message_logging: call.turn_off_message_logging,
                session: call.session.clone(),
            });
            sent.len() == 1
        };
        if let Some(token) = self.cancel.as_ref().filter(|_| first) {
            token.cancel();
            return pending().await;
        }
        Ok(ClassifierReply {
            content: r#"{"tier":"SIMPLE"}"#.to_owned(),
            cost: None,
        })
    }
}
