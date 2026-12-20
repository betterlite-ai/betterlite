use std::time::SystemTime;

use betterlite_bedrock::count_call::counter::{
    BedrockTokenCounter, CountTokensCall, CountTokensDeployment,
};
use betterlite_bedrock::count_call::handler::BedrockCountTokensHandler;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::types::ModelDeployment;
use betterlite_http::proxy::ProxiedClient;

use super::super::TokenCountRequest;
use super::super::TokenCountResponse;
use super::super::UtilityRouteError;
use super::super::decode;
use super::super::metadata::param_map;
use super::count::list_json;

// BedrockTokenCounter.count_tokens: the deployment reaches the handler as the param map it reads
pub(super) async fn bedrock_count(
    counter: &BedrockTokenCounter<BedrockCountTokensHandler<ProxiedClient, AwsCredentialChain>>,
    deployment: &ModelDeployment,
    model_to_use: &str,
    request: &TokenCountRequest,
) -> Result<Option<TokenCountResponse>, UtilityRouteError> {
    let messages = list_json(request.messages.as_ref());
    let tools = list_json(request.tools.as_ref());
    let parameters = CountTokensDeployment {
        litellm_params: param_map(&deployment.litellm_params),
    };
    let call = CountTokensCall {
        model_to_use,
        messages: messages.as_ref(),
        deployment: Some(&parameters),
        request_model: &request.model,
        tools: tools.as_ref(),
        system: request.system.as_ref(),
        now: SystemTime::now(),
    };
    Box::pin(counter.count_tokens(&call))
        .await
        .map(|response| decode(&response))
        .transpose()
}
