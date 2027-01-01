pub(crate) mod agent;
mod answers;
mod direct;
pub(crate) mod pipeline;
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
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::PreCall;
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

// ProxyBaseLLMRequestProcessing.base_process_llm_request for the Google generation routes, built once per server; generic is RouterCalls' generic call
pub struct GoogleGeneration {
    pub(crate) state: Arc<ServerState>,
    pub(crate) pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
    pub(crate) sdk_call: Arc<GoogleSdkCall>,
    pub(crate) generic: Arc<RouterGeneric>,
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
