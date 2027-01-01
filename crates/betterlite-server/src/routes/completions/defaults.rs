use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::completion_chat_bridge::CompletionEndpoint;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_provider::hosted_platform_dispatch::gateway::HostedPlatform;
use betterlite_provider::provider::Provider;
use indexmap::IndexMap;

pub(super) fn with_text_defaults(data: JsonMap, deployment: &ChatDeployment) -> JsonMap {
    let mut kwargs: IndexMap<_, _> = data.into_iter().collect();
    let provider = Provider::slug(deployment);
    deployment.request_params.text.fill(&mut kwargs, provider);
    kwargs.into_iter().collect()
}

pub(super) fn fill(
    kwargs: &mut IndexMap<String, JsonValue>,
    deployment: &ChatDeployment,
    endpoint: CompletionEndpoint,
) {
    let provider = Provider::slug(deployment);
    deployment.request_params.text.fill(kwargs, provider);
    if endpoint == CompletionEndpoint::Chat {
        // Guided decoding builds a body before chat defaults run, so start with the router's effective body.
        if kwargs.get("extra_body").is_none_or(JsonValue::is_null)
            && let Some(extra) = &deployment.request_params.extra_body
            && let Ok(value) = serde_json::to_value(extra)
        {
            kwargs.insert(String::from("extra_body"), value);
        }
        let direct = kwargs
            .shift_remove("base_model")
            .filter(JsonValue::is_string);
        if (matches!(provider, "azure" | "openai") || HostedPlatform::from_slug(provider).is_some())
            && let Some(base) = direct.or_else(|| match &deployment.base_model {
                Some(Json::Text(name)) => Some(JsonValue::from(name.clone())),
                Some(_) | None => kwargs.get("model_info")?.get("base_model").cloned(),
            })
        {
            kwargs.insert(String::from("base_model"), base);
        }
    }
}
