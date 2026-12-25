use std::collections::BTreeMap;
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_bedrock::bedrock_settings::BedrockError;
use betterlite_bedrock::count_call::handler::{
    CountTokensHandler, CountTokensHandlerError, CountTokensHandlerRequest, ParamMap,
};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_body::JsonObject;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde_json::value::to_raw_value;

use crate::bedrock_llm_route::{CountTokensBackend, CountTokensFailure};

// B641's BedrockCountTokensHandler behind B3620's backend port, generic over the handler so a test records the call
pub struct CountTokensAdapter<Handler> {
    pub handler: Handler,
}

#[async_trait]
impl<Handler> CountTokensBackend for CountTokensAdapter<Handler>
where
    Handler: CountTokensHandler,
{
    async fn handle_count_tokens_request(
        &self,
        request_data: &JsonObject,
        litellm_params: &IndexMap<String, JsonValue>,
        resolved_model: &str,
    ) -> Result<JsonValue, CountTokensFailure> {
        let body = request_body(request_data)?;
        let params = param_map(litellm_params)?;
        let request = CountTokensHandlerRequest {
            request_data: &body,
            litellm_params: &params,
            resolved_model,
        };
        let counted = self
            .handler
            .handle_count_tokens_request(&request, SystemTime::now())
            .await;
        match counted {
            Ok(reply) => serde_json::to_value(reply)
                .map_err(|error| CountTokensFailure::Other(error.to_string())),
            Err(CountTokensHandlerError::Record { status, error }) => {
                Err(bedrock_failure(status, &error))
            }
            Err(CountTokensHandlerError::Header(error)) => {
                Err(CountTokensFailure::Other(error.to_string()))
            }
        }
    }
}

fn request_body(request_data: &JsonObject) -> Result<IndexMap<String, Json>, CountTokensFailure> {
    let mut body = IndexMap::new();
    for (name, value) in request_data {
        let field = serde_json::from_value::<Json>(value.clone())
            .map_err(|error| CountTokensFailure::Other(error.to_string()))?;
        body.insert(name.clone(), field);
    }
    Ok(body)
}

fn param_map(litellm_params: &IndexMap<String, JsonValue>) -> Result<ParamMap, CountTokensFailure> {
    let mut params = ParamMap::new();
    for (name, value) in litellm_params {
        let raw =
            to_raw_value(value).map_err(|error| CountTokensFailure::Other(error.to_string()))?;
        params.insert(name.clone(), raw);
    }
    Ok(params)
}

// e.response.headers as httpx lists them: a repeated header joins its values, and an empty set is falsy
fn bedrock_failure(status: u16, error: &BedrockError) -> CountTokensFailure {
    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    for (name, value) in &error.response_headers {
        headers
            .entry(name.clone())
            .and_modify(|joined| {
                joined.push_str(", ");
                joined.push_str(value);
            })
            .or_insert_with(|| value.clone());
    }
    CountTokensFailure::Bedrock {
        status,
        message: error.error.message.clone(),
        response_headers: (!headers.is_empty()).then_some(headers),
    }
}
