use betterlite_config::sections::transcription_call::Settings;
use betterlite_context::media_config_selection::audio_transcription::{
    AudioTranscriptionConfigTag, select_transcription_config,
};
use betterlite_context::media_optional_params::transcription::{
    TranscriptionRequest, transcription_optional_params,
};
use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::filters::{Endpoint, non_default_kwargs};
use betterlite_context::non_default_params::mapper::{DropPolicy, OptionalParamsMapper};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::resolution::{
    ProviderIdentity, ResolutionContext, ResolutionRequest, ResolvedModel, resolve,
};
use betterlite_openai::groq_stt::GroqSttMapper;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Number;

use super::call::TranscriptionCall;
use super::dispatch::TranscriptionDispatch;
use super::error::TranscriptionError;
use super::is_openai_audio_provider;

use crate::api::resource_sdk_settings::live_chains::{LiveChainError, ReadAs, live_value};
use crate::api::speech_call::service::OpenAiSpeech;

// has_native_transcription_endpoint is true for exactly these two provider configs
const NATIVE_ENDPOINT_CONFIGS: [AudioTranscriptionConfigTag; 2] = [
    AudioTranscriptionConfigTag::XAI,
    AudioTranscriptionConfigTag::EdenAI,
];

// everything the provider branches share: the resolved identity, the selected config and the mapped options
pub(super) struct Plan {
    pub model: String,
    pub slug: String,
    pub api_key: Option<SecretString>,
    pub api_base: Option<String>,
    pub config: Option<AudioTranscriptionConfigTag>,
    pub optional_params: Params,
    // the kwargs after atranscription, tags and client were popped, as get_litellm_params sees them
    pub kwargs: Params,
    pub credential_scheme: Option<CredentialScheme>,
}

pub(super) fn prepare<Dispatch>(
    call: &TranscriptionCall,
    dispatch: &Dispatch,
    settings: &Settings,
    resolution: &ResolutionContext<'_>,
    bundled: &ModelCatalog,
) -> Result<Plan, TranscriptionError<Dispatch::Error>>
where
    Dispatch: TranscriptionDispatch,
{
    let requested_base = call.api_base.clone().or_else(|| call.base_url.clone());
    let request = ResolutionRequest {
        model: &call.model,
        custom_llm_provider: call.custom_llm_provider.as_deref(),
        api_base: requested_base.as_deref(),
        api_key: call.api_key.as_ref(),
    };
    let resolved = resolve(&request, resolution)?;
    let slug = resolved.provider.slug().to_owned();
    let config = provider_config(&resolved, resolution, bundled);
    let kwargs = popped_kwargs(call);
    let passed = passed_params(&kwargs, call);
    let groq = GroqSttMapper {
        global_drop_params: settings.drop_params.unwrap_or(false),
    };
    let optional_params = transcription_optional_params(&TranscriptionRequest {
        model: &resolved.model,
        custom_llm_provider: &slug,
        params: &passed,
        drop_policy: drop_policy(settings, call),
        mapper: param_mapper(dispatch, &groq, &slug, config),
    })?;
    Ok(Plan {
        model: resolved.model,
        slug,
        api_key: resolved.api_key.or_else(|| call.api_key.clone()),
        api_base: resolved.api_base,
        config,
        optional_params,
        kwargs,
        credential_scheme: credential_scheme(resolved.provider, config),
    })
}

// the three kwargs the signature pops before get_litellm_params and the optional params read the rest
fn popped_kwargs(call: &TranscriptionCall) -> Params {
    let mut kwargs = call.params.clone();
    kwargs.remove("tags");
    kwargs.remove("atranscription");
    kwargs.remove("client");
    kwargs
}

// get_non_default_transcription_params plus the five signature options get_optional_params_transcription reads
fn passed_params(kwargs: &Params, call: &TranscriptionCall) -> Params {
    let mut passed = non_default_kwargs(kwargs, Endpoint::Transcription);
    // get_optional_params_transcription consumes this control before collecting provider fields.
    passed.remove("drop_params");
    passed.insert(
        String::from("language"),
        call.language
            .as_deref()
            .map_or(JsonValue::Null, |text| JsonValue::Text(text.to_owned())),
    );
    passed.insert(
        String::from("prompt"),
        call.prompt
            .as_deref()
            .map_or(JsonValue::Null, |text| JsonValue::Text(text.to_owned())),
    );
    passed.insert(
        String::from("response_format"),
        call.response_format
            .as_deref()
            .map_or(JsonValue::Null, |text| JsonValue::Text(text.to_owned())),
    );
    passed.insert(
        String::from("timestamp_granularities"),
        call.timestamp_granularities
            .as_ref()
            .map_or(JsonValue::Null, |values| {
                JsonValue::Array(values.iter().cloned().map(JsonValue::Text).collect())
            }),
    );
    passed.insert(
        String::from("temperature"),
        call.temperature.map_or(JsonValue::Null, |value| {
            JsonValue::Number(Number::from(value))
        }),
    );
    passed
}

// get_non_default_transcription_params' drop policy: the kwargs bool first, then litellm_settings
pub(super) fn drop_policy(settings: &Settings, call: &TranscriptionCall) -> DropPolicy {
    DropPolicy {
        drop_params: call.params.get("drop_params").and_then(bool_value),
        litellm_drop_params: settings.drop_params.unwrap_or(false),
    }
}

pub(super) const fn bool_value(value: &JsonValue) -> Option<bool> {
    match value {
        JsonValue::Bool(flag) => Some(*flag),
        JsonValue::Null
        | JsonValue::Number(_)
        | JsonValue::Text(_)
        | JsonValue::Array(_)
        | JsonValue::Object(_) => None,
    }
}

// get_provider_audio_transcription_config, which only a known provider has
fn provider_config(
    resolved: &ResolvedModel,
    resolution: &ResolutionContext<'_>,
    bundled: &ModelCatalog,
) -> Option<AudioTranscriptionConfigTag> {
    match &resolved.provider {
        ProviderIdentity::Known(provider) => {
            select_transcription_config(&resolved.model, *provider, resolution.catalog, bundled)
        }
        ProviderIdentity::Anyscale | ProviderIdentity::Custom(_) => None,
    }
}

// get_optional_params_transcription runs its hard-wired groq branch before any provider config
fn param_mapper<'mapper, Dispatch>(
    dispatch: &'mapper Dispatch,
    groq: &'mapper GroqSttMapper,
    slug: &str,
    config: Option<AudioTranscriptionConfigTag>,
) -> Option<&'mapper dyn OptionalParamsMapper>
where
    Dispatch: TranscriptionDispatch,
{
    if slug == "groq" {
        return Some(groq);
    }
    dispatch.mapper(slug, config)
}

pub(super) enum CredentialScheme {
    Azure,
    OpenAi(ProviderIdentity),
}

fn credential_scheme(
    provider: ProviderIdentity,
    config: Option<AudioTranscriptionConfigTag>,
) -> Option<CredentialScheme> {
    let azure = matches!(
        provider,
        ProviderIdentity::Known(ProviderId::Azure | ProviderId::AzureAi)
    );
    if azure && config.is_none() {
        return Some(CredentialScheme::Azure);
    }
    let native = config.is_some_and(|tag| NATIVE_ENDPOINT_CONFIGS.contains(&tag));
    (is_openai_audio_provider(provider.slug()) && !native)
        .then_some(CredentialScheme::OpenAi(provider))
}

pub(super) enum BranchCredentials {
    Azure(AzureCredentials),
    OpenAi(OpenAiCredentials),
}

pub struct OpenAiCredentials {
    pub api_base: Option<String>,
    pub api_key: Option<SecretString>,
    pub organization: Option<String>,
}

pub(super) struct AzureCredentials {
    pub api_base: Option<String>,
    pub api_version: Option<String>,
    pub api_key: Option<SecretString>,
    pub azure_ad_token: Option<SecretString>,
}

pub(super) async fn credentials(
    scheme: &CredentialScheme,
    plan: &Plan,
    call: &TranscriptionCall,
    settings: &Settings,
    secrets: &LiveSecrets,
) -> Result<BranchCredentials, LiveChainError> {
    let base = plan.api_base.as_deref();
    let bases = [base, settings.api_base.as_deref()];
    let key = plan.api_key.as_ref();
    match scheme {
        CredentialScheme::OpenAi(provider) => {
            // A resolved proxy key belongs only to a configured destination.
            let no_base = bases.into_iter().flatten().all(str::is_empty);
            let selected = if no_base { call.api_key.as_ref() } else { key };
            let found = openai_credentials(provider, base, selected, settings, secrets).await?;
            Ok(BranchCredentials::OpenAi(found))
        }
        CredentialScheme::Azure => {
            let read = ReadAs::SecretStr;
            let versions = [&call.api_version, &settings.api_version].map(Option::as_deref);
            let token = [call
                .azure_ad_token
                .as_ref()
                .map(SecretString::expose_secret)];
            let keys = [key, settings.api_key.as_ref(), settings.azure_key.as_ref()];
            let tiers = keys.map(|tier| tier.map(SecretString::expose_secret));
            let api_base = live_value(secrets, &bases, &["AZURE_API_BASE"], read).await?;
            let api_version = live_value(secrets, &versions, &["AZURE_API_VERSION"], read).await?;
            let azure_ad_token = live_value(secrets, &token, &["AZURE_AD_TOKEN"], read).await?;
            let api_key = live_value(secrets, &tiers, &["AZURE_API_KEY"], read).await?;
            Ok(BranchCredentials::Azure(AzureCredentials {
                api_base: api_base.map(|value| value.expose_secret().to_owned()),
                api_version: api_version.map(|value| value.expose_secret().to_owned()),
                api_key,
                azure_ad_token,
            }))
        }
    }
}

pub async fn openai_credentials(
    provider: &ProviderIdentity,
    base: Option<&str>,
    key: Option<&SecretString>,
    settings: &Settings,
    secrets: &LiveSecrets,
) -> Result<OpenAiCredentials, LiveChainError> {
    let bases = [base, settings.api_base.as_deref()];
    if !OpenAiSpeech::CREDENTIAL_PROVIDERS.contains(provider) {
        let keys = [key, settings.api_key.as_ref()];
        let (api_base, api_key) = OpenAiSpeech::provider_connection(secrets, bases, keys).await?;
        return Ok(OpenAiCredentials {
            api_base,
            api_key,
            organization: None,
        });
    }
    let api_base = OpenAiSpeech::base(secrets, bases).await?;
    let org = [settings.organization.as_deref()];
    let organization = live_value(secrets, &org, &["OPENAI_ORGANIZATION"], ReadAs::Secret).await?;
    let keys = [key, settings.api_key.as_ref(), settings.openai_key.as_ref()];
    let tiers = keys.map(|tier| tier.map(SecretString::expose_secret));
    let api_key = live_value(secrets, &tiers, &["OPENAI_API_KEY"], ReadAs::Secret).await?;
    Ok(OpenAiCredentials {
        api_base: Some(api_base),
        api_key,
        organization: organization.map(|value| value.expose_secret().to_owned()),
    })
}
