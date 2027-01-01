use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::class_name;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_server_inference::keyword_arguments::keyword_arguments;
use betterlite_server_inference::shadow_calls::{ShadowCall, ShadowRouter, ShadowRouterError};
use serde_json::Number;

use super::router_call::routed_body;
use crate::app::inference::own_call_logging::OwnCallLogging;

const STREAM_ANSWER: &str = "the shadow router call answered a stream";
const REPEATED_KEYWORD_CLASS: &str = "TypeError";

pub(crate) struct RouterShadow {
    pub(crate) completion: RouterCompletion,
    pub(crate) logging: Arc<OwnCallLogging>,
}

// _call_router_shadow's keywords: model, messages, metadata, num_retries, fallbacks, then **shadow_params
pub(super) fn shadow_arguments(call: ShadowCall<'_>) -> Result<RequestMap, ShadowRouterError> {
    let fixed = RequestMap::from([
        (String::from("model"), Json::Text(call.model.to_owned())),
        (String::from("messages"), Json::List(call.messages)),
        (
            String::from("metadata"),
            Json::Object(call.metadata.clone()),
        ),
        (
            String::from("num_retries"),
            Json::Number(Number::from(call.num_retries)),
        ),
        (String::from("fallbacks"), Json::List(call.fallbacks)),
    ]);
    keyword_arguments(fixed, call.params).map_err(|error| ShadowRouterError {
        class: REPEATED_KEYWORD_CLASS.to_owned(),
        location: None,
        message: error.to_string(),
    })
}

#[async_trait]
impl ShadowRouter for RouterShadow {
    // the router cannot write a routing decision back into the borrowed metadata, as a plain model group never does
    async fn acompletion(&self, call: ShadowCall<'_>) -> Result<Json, ShadowRouterError> {
        let request = shadow_arguments(call)?;
        routed_body(&self.completion, &self.logging, request, STREAM_ANSWER)
            .await
            .map_err(|failure| ShadowRouterError {
                class: class_name(&failure.class).to_owned(),
                location: None,
                message: failure.to_string(),
            })
    }
}
