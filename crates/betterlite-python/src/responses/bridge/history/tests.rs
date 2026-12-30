#![cfg(test)]

use std::fmt;
use std::future::ready;
use std::sync::Arc;

use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::chat_response_stream_items::sources::EventSources;
use betterlite_core::api::responses_chat_call::completions::{CompletionClient, CompletionOutput};
use betterlite_core::api::responses_chat_call::records::{
    CompletionArguments, ResponseCall, ResponseChatCall,
};
use betterlite_core::shadow_requests::surfaces::environment::{NoBridge, NoParameters};
use betterlite_openai::api::responses_objects::request_params::ResponsesApiRequestParams;
use indexmap::IndexMap;

use super::{Assembly, merged};

// LiteLLM raises before its completion call; a provider error would leave the bridge error without the session's class
struct Unreached;

impl CompletionClient for Unreached {
    type Error = fmt::Error;

    fn completion(
        &self,
        _arguments: &CompletionArguments,
    ) -> impl Future<Output = Result<CompletionOutput, fmt::Error>> + Send {
        ready(Err(fmt::Error))
    }
}

#[tokio::test]
async fn history_maps_no_messages_to_bad_request() {
    let deps = ResponseChatCall {
        completions: &Unreached,
        limits: ApiLimits::default(),
        cache: Arc::new(DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).unwrap()),
        parameters: &NoParameters,
        probe: &NoBridge,
        route_all_openai_to_responses: false,
    };
    let request: ResponsesApiRequestParams = serde_json::from_str(
        r#"{"model":"gpt-4o-mini","input":[],"previous_response_id":"resp_missing"}"#,
    )
    .unwrap();
    let kwargs = IndexMap::new();
    let call = ResponseCall {
        model: "gpt-4o-mini",
        request: &request,
        custom_llm_provider: None,
        stream: None,
        extra_headers: None,
        kwargs: &kwargs,
        logging: None,
        sources: EventSources::system(),
        context: Assembly,
    };
    let Err(error) = merged(&deps, call).await else {
        panic!("a session merge that leaves no message fails");
    };
    let class = error
        .class
        .expect("the bridge error carries the session's BadRequestError");
    assert_eq!(class.metadata().status_code, 400);
}
