use betterlite_config::types::ModelDeployment;
use betterlite_openai::count_tokens::counter::{CountTokensCall as OpenAiCall, OpenAiTokenCounter};
use betterlite_openai::count_tokens::messages::ChatMessage;
use betterlite_openai::count_tokens::python_text::PyValue;

use super::super::TokenCountRequest;
use super::super::TokenCountResponse;
use super::super::UtilityRouteError;
use super::super::decode;
use super::count::list_json;

// OpenAITokenCounter.count_tokens: the messages typed as the CountTokens API input, tools and system as JSON
pub(super) async fn openai_count(
    counter: &OpenAiTokenCounter,
    deployment: &ModelDeployment,
    model_to_use: &str,
    request: &TokenCountRequest,
) -> Result<Option<TokenCountResponse>, UtilityRouteError> {
    let messages: Vec<ChatMessage> = match list_json(request.messages.as_ref()) {
        Some(value) => decode(&value)?,
        None => Vec::new(),
    };
    let listed_tools = list_json(request.tools.as_ref());
    let typed_tools: Option<Vec<_>> = listed_tools.as_ref().map(decode).transpose()?;
    let typed_system: Option<PyValue> = request.system.as_ref().map(decode).transpose()?;
    let call = OpenAiCall {
        model_to_use,
        messages: &messages,
        deployment: Some(&deployment.litellm_params),
        request_model: &request.model,
        tools: typed_tools.as_deref(),
        system: typed_system.as_ref(),
    };
    counter
        .count_tokens(&call)
        .await
        .map(|response| decode(&response))
        .transpose()
}
