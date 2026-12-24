mod answers;
mod direct;
mod pipeline;
mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::routes::CallType;
use betterlite_sdk::router_generic::RouterGeneric;
use betterlite_vertex::genai::session::Entry;

use crate::api::genai_routes::ports::{
    GenerateContentCall, GenerateContentDispatch, GenerationAnswer,
};
use crate::api::llm_api_exception::LlmApiAnswer;
use crate::app::inference::google_sdk_call::GoogleSdkCall;
use crate::app::inference::router_calls::RouterCalls;
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::PreCall;
use crate::state::ServerState;

// One of the two route types base_process_llm_request runs here: its pre-call route, the call type its hooks name and the SDK entry
#[derive(Clone, Copy)]
struct RouteKind {
    route: RouteType,
    call_type: CallType,
    entry: Entry,
}

const GENERATE: RouteKind = RouteKind {
    route: RouteType::GenerateContent,
    call_type: CallType::AgenerateContent,
    entry: Entry::Await,
};

const STREAM: RouteKind = RouteKind {
    route: RouteType::GenerateContentStream,
    call_type: CallType::AgenerateContentStream,
    entry: Entry::AwaitStream,
};

// ProxyBaseLLMRequestProcessing.base_process_llm_request for the Google generation routes, built once per server
pub struct GoogleGeneration {
    state: Arc<ServerState>,
    pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
    sdk_call: Arc<GoogleSdkCall>,
    generic: Arc<RouterGeneric>,
}

impl GoogleGeneration {
    #[must_use]
    pub fn new(
        state: &Arc<ServerState>,
        pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
        sdk_call: Arc<GoogleSdkCall>,
        calls: &RouterCalls,
    ) -> Self {
        Self {
            state: Arc::clone(state),
            pre_call,
            sdk_call,
            generic: Arc::clone(&calls.generic),
        }
    }
}

#[async_trait]
impl GenerateContentDispatch<UserAPIKeyAuth> for GoogleGeneration {
    async fn generate(
        &self,
        call: GenerateContentCall<'_, UserAPIKeyAuth>,
    ) -> Result<GenerationAnswer, LlmApiAnswer> {
        Box::pin(self.run(&call, GENERATE)).await
    }

    async fn stream(
        &self,
        call: GenerateContentCall<'_, UserAPIKeyAuth>,
    ) -> Result<GenerationAnswer, LlmApiAnswer> {
        Box::pin(self.run(&call, STREAM)).await
    }
}
