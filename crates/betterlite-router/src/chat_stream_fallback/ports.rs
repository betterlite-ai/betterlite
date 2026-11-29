use async_trait::async_trait;
use betterlite_error::error::details::{MidStreamFallbackDetails, MidStreamStatus};
use betterlite_error::error::{ErrorClass, ErrorContext, class_message};
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::chat_stream_fallback::adoption::StreamItem;
use crate::model_catalog_lookup::alias::AliasMap;
use crate::router_predicates::JsonMap;

// What a provider stream ends with: the class its wrapper raises, and the exception it raises in its place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamFailure {
    pub class: ErrorClass,
    pub original: Option<ErrorClass>,
}

impl StreamFailure {
    // A MidStreamFallbackError surfaces its original exception when it has one, and itself otherwise.
    #[must_use]
    pub fn raised(self) -> ErrorClass {
        self.original.unwrap_or(self.class)
    }
}

// _handle_stream_fallback_error: a non-429 4xx raises as mapped, and every other failure becomes a fallback.
#[must_use]
pub fn mid_stream_failure(
    class: ErrorClass,
    response_uptil_now: String,
    is_pre_first_chunk: bool,
    model: &str,
    provider: Option<&str>,
) -> StreamFailure {
    let status = class.metadata().status_code;
    if (400..500).contains(&status) && status != 429 {
        return StreamFailure {
            class,
            original: None,
        };
    }
    let provider = provider
        .filter(|name| !name.is_empty())
        .unwrap_or("anthropic");
    let details = MidStreamFallbackDetails {
        context: ErrorContext {
            message: class_message(&class),
            model: Some(model.to_owned()),
            provider: Some(provider.to_owned()),
            max_retries: None,
            num_retries: None,
            body_type: None,
            body_param: None,
            body_code: None,
        },
        original_status: MidStreamStatus(status),
        generated_content: response_uptil_now,
        is_pre_first_chunk,
    };
    StreamFailure {
        class: ErrorClass::MidStreamFallback(Box::new(details)),
        original: Some(class),
    }
}

// The request the fallback walk starts from: Router._acompletion_streaming_iterator's arguments.
pub struct Arguments {
    pub model_group: String,
    pub messages: Json,
    pub kwargs: JsonMap,
    pub aliases: AliasMap,
    pub fallbacks: Json,
    pub context_window_fallbacks: Json,
    pub content_policy_fallbacks: Json,
}

// The identity FallbackStreamWrapper.__init__ copies from the first attempt's response.
pub struct WrapperState {
    pub model: String,
    pub provider: Option<String>,
    pub hidden_params: JsonObject,
    pub response_headers: Option<AdditionalHeaders>,
}

// initial_kwargs.get(key, self.key): a request may carry its own chain, and an explicit null overrides it.
pub(super) fn chain(kwargs: &JsonMap, key: &str, configured: &Json) -> Json {
    kwargs
        .get(key)
        .map_or_else(|| configured.clone(), Json::clone)
}

// The provider stream the router picked first; its wrapper has already named any failure.
#[async_trait]
pub trait PrimaryStream: Send {
    async fn next_item(&mut self) -> Result<Option<StreamItem>, StreamFailure>;
    async fn close(&mut self);
}

// The stream a fallback target serves, with the identity the wrapper adopts when it takes over.
#[async_trait]
pub trait FallbackStream: Send {
    fn hidden_params(&self) -> JsonObject;
    fn response_headers(&self) -> Option<AdditionalHeaders>;
    async fn next_item(&mut self) -> Result<Option<StreamItem>, StreamFailure>;
    async fn close(&mut self);
}

// The deployment slot an attempt holds: AsyncExitStack.aclose is one-effective, so release happens once.
pub trait DeploymentHold: Send {
    fn release(self: Box<Self>);
}

// deployment_slot=None holds nothing to release.
pub struct NoDeploymentHold;

impl DeploymentHold for NoDeploymentHold {
    fn release(self: Box<Self>) {}
}

pub enum FallbackResponse {
    Stream(Box<dyn FallbackStream>),
    NonStreaming,
}

// async_function_with_fallbacks_common_utils' arguments, after the wrapper's kwargs updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    pub failure: ErrorClass,
    pub kwargs: JsonMap,
    pub model_group: String,
    pub fallbacks: Json,
    pub context_window_fallbacks: Json,
    pub content_policy_fallbacks: Json,
    pub include_fallback_errors: bool,
    pub disable_fallbacks: bool,
}

// Router.async_function_with_fallbacks_common_utils, which B399 owns; the port carries its call.
#[async_trait]
pub trait FallbackLauncher: Send {
    async fn launch(&mut self, launch: Launch) -> Result<FallbackResponse, StreamFailure>;
}
