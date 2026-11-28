use betterlite_config::types::ModelDeployment;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::gigachat_utils::get_api_base;
use betterlite_provider::regional_host_dispatch::gateway::Regional;

// The regional arms read only the deployment's own key and base; resolve_with filled both from the OpenAI chain.
pub(super) fn apply_regional_defaults(
    resolved: &mut ChatDeployment,
    deployment: &ModelDeployment,
    regional: Regional,
    gigachat_base: Option<&str>,
) {
    resolved
        .api_key
        .clone_from(&deployment.litellm_params.api_key);
    resolved.organization = None;
    let configured = deployment
        .litellm_params
        .api_base
        .as_deref()
        .filter(|base| !base.is_empty());
    if configured.is_some() {
        return;
    }
    resolved.authorization = None;
    resolved.api_base = match regional {
        Regional::Gigachat => get_api_base(None, gigachat_base),
        Regional::Minimax
        | Regional::NlpCloud
        | Regional::Dashscope
        | Regional::Qwencloud
        | Regional::QwenAiPlatform
        | Regional::Ai21Chat
        | Regional::Modelscope
        | Regional::Tencent
        | Regional::Volcengine => String::new(),
    };
}
