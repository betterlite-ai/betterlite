use super::error::BindingError;
use crate::operation::{ChatOperation, OperationError};
use crate::prepared::body::headers::sdk_accept;
use crate::prepared::body::{chat_request_fields, convert};
use crate::prepared::deployment::Deployment;
use betterlite_config::sections::compatible_provider_settings::Settings;
use betterlite_config::sections::gdc_settings::CallSettings;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::agent_and_diffusion_hosts::{
    gradient::GradientAiConfig, heroku::HerokuChatConfig,
};
use betterlite_openai::bytez_wire::environment as bytez;
use betterlite_openai::bytez_wire::messages::RawMessage;
use betterlite_openai::cometapi_wire::chat as cometapi;
use betterlite_openai::compatible_wire::header_map;
use betterlite_openai::gdc_policy;
use betterlite_openai::host_model_identity::datarobot_api_base;
use betterlite_openai::hosted_chat_options::featherless;
use betterlite_openai::json_provider_policy::ChatPolicy;
use betterlite_openai::openai_base_config::Headers;
use betterlite_prompts::arguments::json::Object;
use http::HeaderMap;
use secrecy::ExposeSecret as _;
use url::Url;

pub(super) fn endpoint(
    provider: ProviderId,
    deployment: &Deployment,
    settings: &Settings,
    optional: &Object,
    json: Option<&ChatPolicy>,
) -> Result<Url, BindingError> {
    let base = Some(deployment.api_base.as_str());
    if let Some(policy) = json {
        return Ok(Url::parse(&policy.complete_url(base))?);
    }
    if provider == ProviderId::GradientAi {
        return Ok(Url::parse(&GradientAiConfig::get_complete_url(
            &settings.agent_hosts,
            base,
        ))?);
    }
    if provider == ProviderId::Heroku {
        return Ok(Url::parse(&HerokuChatConfig::get_complete_url(
            &settings.agent_hosts,
            base,
            deployment.api_key.as_ref(),
        )?)?);
    }
    if provider == ProviderId::Cometapi {
        return Ok(Url::parse(&cometapi::complete_url(base))?);
    }
    if provider == ProviderId::Datarobot {
        return Ok(Url::parse(&datarobot_api_base(&deployment.api_base)?)?);
    }
    special_endpoint(provider, deployment, settings, optional)
}

fn special_endpoint(
    provider: ProviderId,
    deployment: &Deployment,
    settings: &Settings,
    optional: &Object,
) -> Result<Url, BindingError> {
    if provider == ProviderId::Gdc {
        let fallback = CallSettings::default();
        let call = deployment
            .regional
            .as_deref()
            .and_then(|runtime| runtime.compatible.gdc_models.get(&deployment.model))
            .unwrap_or(&fallback);
        return Ok(Url::parse(&gdc_policy::complete_url(
            Some(&deployment.api_base),
            call,
            &settings.gdc.global,
            optional,
            &deployment.model,
        )?)?);
    }
    if provider == ProviderId::Bytez {
        return Ok(Url::parse(&bytez::complete_url(&deployment.model)?)?);
    }
    if deployment.api_base.is_empty() {
        return Err(BindingError::MissingApiBase { provider });
    }
    Ok(deployment.endpoint.clone())
}

pub(super) fn headers(
    provider: ProviderId,
    chat: &ChatOperation,
    deployment: &Deployment,
    explicit: Option<Headers>,
) -> Result<HeaderMap, BindingError> {
    let mut headers = explicit.unwrap_or_default();
    if provider == ProviderId::Gdc {
        let fields = chat_request_fields(&chat.request)?;
        return super::gdc::bearer_headers(deployment, headers, &convert(fields.params)?);
    }
    if provider == ProviderId::Bytez {
        let messages: Vec<RawMessage> = convert(&chat.request.messages)?;
        return sensitive_headers(&bytez::validate_environment(
            headers,
            &messages,
            deployment.api_key.as_ref(),
        )?);
    }
    if provider == ProviderId::FeatherlessAi {
        let mut validated = featherless::validate_environment(deployment.api_key.as_ref(), None)?;
        sdk_accept(&mut validated, deployment);
        validated.extend(headers);
        return sensitive_headers(&validated);
    }
    common_headers(provider, deployment, &mut headers)?;
    sensitive_headers(&headers)
}

fn common_headers(
    provider: ProviderId,
    deployment: &Deployment,
    headers: &mut Headers,
) -> Result<(), OperationError> {
    let key = deployment
        .api_key
        .as_ref()
        .ok_or(OperationError::MissingApiKey)?;
    headers
        .entry(String::from("Authorization"))
        .or_insert_with(|| format!("Bearer {}", key.expose_secret()));
    headers
        .entry(String::from("content-type"))
        .or_insert_with(|| String::from("application/json"));
    // text-completion-inception always uses the SDK text client, even under the experimental handler
    if provider == ProviderId::TextCompletionInception {
        let mut sdk = deployment.clone();
        sdk.regional = None;
        sdk_accept(headers, &sdk);
        return Ok(());
    }
    if !matches!(
        provider,
        ProviderId::Cometapi
            | ProviderId::Compactifai
            | ProviderId::Datarobot
            | ProviderId::Deepseek
            | ProviderId::GradientAi
            | ProviderId::Heroku
    ) {
        sdk_accept(headers, deployment);
    }
    Ok(())
}

pub(super) fn sensitive_headers(headers: &Headers) -> Result<HeaderMap, BindingError> {
    let mut converted = header_map(headers)?;
    if let Some(value) = converted.get_mut("authorization") {
        value.set_sensitive(true);
    }
    Ok(converted)
}
