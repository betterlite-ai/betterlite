use betterlite_anthropic::count_tokens::counter::{AnthropicTokenCounter, CountTokensCall};
use betterlite_config::types::ModelDeployment;
use betterlite_http::proxy::ProxiedClient;

use super::super::TokenCountRequest;
use super::super::TokenCountResponse;
use super::super::UtilityRouteError;
use super::super::decode;
use super::count::list_json;

// AnthropicTokenCounter.count_tokens: messages, contents, tools and system stay the JSON the caller sent
pub(super) async fn anthropic_count(
    counter: &AnthropicTokenCounter<ProxiedClient>,
    deployment: &ModelDeployment,
    model_to_use: &str,
    request: &TokenCountRequest,
) -> Result<Option<TokenCountResponse>, UtilityRouteError> {
    let (messages, contents, tools) = (
        list_json(request.messages.as_ref()),
        list_json(request.contents.as_ref()),
        list_json(request.tools.as_ref()),
    );
    let call = CountTokensCall {
        model_to_use,
        messages: messages.as_ref(),
        contents: contents.as_ref(),
        deployment: Some(&deployment.litellm_params),
        request_model: &request.model,
        tools: tools.as_ref(),
        system: request.system.as_ref(),
    };
    counter
        .count_tokens(&call)
        .await
        .map(|response| decode(&response))
        .transpose()
}
