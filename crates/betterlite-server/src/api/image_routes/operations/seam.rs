use std::borrow::Cow;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_azure::credentials::source::CallableTokenProvider;
use betterlite_config::types::ModelDeployment;
use betterlite_context::media_config_selection::image_generation::{
    ImageGenerationConfigTag, select_image_generation,
};
use betterlite_context::non_default_params::mapper::OptionalParamsMapper;
use betterlite_core::api::image_generation_call::error::{
    ImageGenerationException, provider_failure, value_failure,
};
use betterlite_core::api::image_generation_call::operations::{
    Branch, BranchAnswer, EntraRequest, FoundryAuthRequest, Headers, ImageGenerationOperations,
    Params,
};
use betterlite_core::api::image_generation_call::plan::ImageGenerationAnswer;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::operation::image_generation::{ImageGenerationResult, ImageRouteFailure};
use betterlite_error::dispatch::RawException;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::ProviderIdentity;
use betterlite_openai::edenai_image::ImageReply;
use betterlite_openai::image_generation::reply::ImageGenerationReply;
use betterlite_openai::openrouter_image::shared::{ImageHiddenParams, resolved_key};
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};

use super::super::{ImageCalls, error};
use super::answer::{answered, generated};
use super::mapper::RouteMapper;
use super::{GenerationSetup, azure, bedrock, bfl, generic, openai};

// what an arm that answers the route itself leaves for finish: the SDK's own result, or a reply B998's response cannot carry
pub(super) enum Kept {
    Sdk(ImageGenerationResult),
    Reply(ImageGenerationReply),
    Eden(ImageReply),
    // the hidden params an arm's reply set beside the ImageResponse B998 answers, such as OpenRouter's reported cost
    Hidden(ImageHiddenParams),
}

// B998's operations for one route call; the OpenAI arm's own reply and raw body wait here for the route's answer
pub(super) struct RouteImageOperations<'call> {
    pub(super) calls: &'call ImageCalls,
    // the picked deployment's model_list entry, which tells a key or base the deployment set from one resolution filled
    pub(super) entry: Option<&'call ModelDeployment>,
    pub(super) prompt_override: Option<Json>,
    pub(super) kept: Mutex<Option<Kept>>,
    // ModelScope credentials and CometAPI response conversion depend on the config behind the OpenAI arm
    pub(super) picked: Mutex<Option<ImageGenerationConfigTag>>,
}

impl RouteImageOperations<'_> {
    // CometAPI sends the SDK request but returns LiteLLM's converted ImageResponse
    pub(super) fn finish(
        &self,
        answer: Result<ImageGenerationAnswer, ImageGenerationException>,
    ) -> Result<ImageGenerationResult, ImageRouteFailure> {
        let kept = self
            .kept
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        match (answer, kept) {
            (Ok(_answer), Some(Kept::Sdk(result))) => {
                let picked = self
                    .picked
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                if matches!(picked, Some(ImageGenerationConfigTag::CometApi(_))) {
                    answered(result.reply)
                } else {
                    Ok(result)
                }
            }
            (Ok(_answer), Some(Kept::Reply(reply))) => answered(reply),
            (Ok(_answer), Some(Kept::Eden(image))) => Ok(with_hidden_params(
                answered(image.reply)?,
                Json::Object(image.hidden_params),
            )),
            (Ok(planned), Some(Kept::Hidden(hidden))) => {
                let params = transcode(&hidden)
                    .map_err(|source| error::provider_failure(500, source.to_string()))?;
                Ok(with_hidden_params(generated(planned.response)?, params))
            }
            (Ok(planned), None) => generated(planned.response),
            (Err(ImageGenerationException::Mapped { class, message }), _kept) => Err(
                error::provider_failure(class.metadata().status_code, message),
            ),
            (Err(ImageGenerationException::UnknownProvider { message }), _kept) => {
                Err(error::provider_failure(400, message))
            }
        }
    }
}

// the route reads the cost header from _hidden_params and takes them off before the hooks and the public body
fn with_hidden_params(mut result: ImageGenerationResult, params: Json) -> ImageGenerationResult {
    if let Json::Object(body) = &mut result.body {
        body.insert("_hidden_params".to_owned(), params);
    }
    result
}

// B998's ValueError for a provider without an image config, answered for every branch the route has no send for
pub(super) fn not_supported(provider: &str, model: Option<&str>) -> Box<RawException> {
    Box::new(value_failure(
        &format!("image generation config is not supported for {provider}"),
        model,
        Some(provider),
    ))
}

// ChatDeployment.api_base omits both URL credentials and the query. Only restore the trusted
// query for OpenRouter's outbound URL, before its config checks for a /chat/completions suffix.
pub(in crate::api::image_routes) fn outbound_base<'base>(
    entry: Option<&ModelDeployment>,
    base: &'base str,
) -> Cow<'base, str> {
    let configured = entry.and_then(|item| {
        let params = &item.litellm_params;
        params.model.as_deref()?.strip_prefix("openrouter/")?;
        params.api_base.as_deref()?.split_once('?')
    });
    match configured {
        Some((_, query)) => Cow::Owned(format!("{base}?{query}")),
        None => Cow::Borrowed(base),
    }
}

// a text value of the litellm_params B998 built, such as the api_base the generic arm wrote before any secret
pub(in crate::api::image_routes) fn text_param<'params>(
    params: &'params Params,
    name: &str,
) -> Option<&'params str> {
    match params.get(name) {
        Some(Json::Text(value)) => Some(value.as_str()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}

// a failed secret manager read surfaces as the call's failure, the way get_secret_str raises
pub(super) fn looked_up<Answer>(
    answer: Result<Answer, SecretLookupError>,
    model: Option<&str>,
    provider: &str,
) -> Result<Answer, Box<RawException>> {
    answer.map_err(|source| {
        let message = source.to_string();
        Box::new(provider_failure(
            500,
            &message,
            model.unwrap_or_default(),
            provider,
            "Exception",
        ))
    })
}

// a config's `value or get_secret_str(name)` over its names in order, read only when the call leaves the value unset
pub(super) async fn configured_secret(
    operations: &RouteImageOperations<'_>,
    unset: bool,
    names: &[&str],
    model: Option<&str>,
    provider: &str,
) -> Result<Option<SecretString>, Box<RawException>> {
    if !unset {
        return Ok(None);
    }
    let answer = operations.calls.generation.secrets.first_str(names).await;
    looked_up(answer, model, provider)
}

// the get_secret_str names a config reads: its key names in order, then its base
pub(in crate::api::image_routes) struct SecretNames<'names> {
    pub(in crate::api::image_routes) keys: &'names [&'names str],
    pub(in crate::api::image_routes) base: &'names str,
}

// RecraftImageGenerationConfig and RecraftImageEditConfig read the same two names
pub(in crate::api::image_routes) const RECRAFT_SECRETS: SecretNames<'static> = SecretNames {
    keys: &["RECRAFT_API_KEY"],
    base: "RECRAFT_API_BASE",
};

const OPENROUTER_SECRETS: SecretNames<'static> = SecretNames {
    keys: &["OPENROUTER_API_KEY"],
    base: "OPENROUTER_API_BASE",
};

// what the reads found: a key only where the call has none, a base only where the call has none and some key is set
pub(in crate::api::image_routes) struct ConfigSecrets {
    pub(in crate::api::image_routes) key: Option<SecretString>,
    pub(in crate::api::image_routes) base: Option<SecretString>,
}

// validate_environment reads the key without a key of the call's own and raises without any key before get_complete_url reads the base without a base of the call's own
pub(in crate::api::image_routes) async fn config_secrets(
    secrets: &LiveSecrets,
    names: &SecretNames<'_>,
    own_key: Option<&SecretString>,
    own_base: Option<&str>,
) -> Result<ConfigSecrets, SecretLookupError> {
    let key_unset = own_key.is_none_or(|key| key.expose_secret().is_empty());
    let key = if key_unset {
        secrets.first_str(names.keys).await?
    } else {
        None
    };
    let keyed = !key_unset || key.is_some();
    let base = if keyed && own_base.is_none_or(str::is_empty) {
        secrets.secret_str(names.base).await?
    } else {
        None
    };
    Ok(ConfigSecrets { key, base })
}

// OpenRouterImageEditConfig's key chain: the call's key, then litellm.api_key, then OPENROUTER_API_KEY, and OPENROUTER_API_BASE once some key is set
pub(in crate::api::image_routes) async fn openrouter_secrets<'setup>(
    setup: &'setup GenerationSetup,
    own_key: Option<&'setup SecretString>,
    own_base: Option<&str>,
) -> Result<(Option<&'setup SecretString>, ConfigSecrets), SecretLookupError> {
    let global_key = setup.settings.api_key.as_ref();
    let keyed = resolved_key([own_key, global_key, None]);
    let found = config_secrets(&setup.secrets, &OPENROUTER_SECRETS, keyed, own_base).await?;
    Ok((global_key, found))
}

impl ImageGenerationOperations for RouteImageOperations<'_> {
    // ProviderConfigManager's answer, kept only for the tags whose send arm the route has
    fn generation_config(
        &self,
        model: Option<&str>,
        provider: &ProviderIdentity,
    ) -> Option<ImageGenerationConfigTag> {
        let ProviderIdentity::Known(id) = provider else {
            return None;
        };
        let tag = select_image_generation(model.unwrap_or_default(), *id)?;
        RouteMapper::for_tag(&tag, &self.calls.executor.model_cost)?;
        *self.picked.lock().unwrap_or_else(PoisonError::into_inner) = Some(tag.clone());
        Some(tag)
    }

    fn options_mapper(
        &self,
        config: &ImageGenerationConfigTag,
    ) -> Option<Box<dyn OptionalParamsMapper + '_>> {
        let mapper = RouteMapper::for_tag(config, &self.calls.executor.model_cost)?;
        Some(Box::new(mapper))
    }

    fn bedrock_mapper(&self) -> Option<&dyn OptionalParamsMapper> {
        Some(&RouteMapper::Bedrock)
    }

    fn entra_token_provider(
        &self,
        request: EntraRequest<'_>,
    ) -> Option<Arc<dyn CallableTokenProvider>> {
        Some(azure::entra_provider(self, &request))
    }

    fn foundry_auth_headers(
        &self,
        request: FoundryAuthRequest<'_>,
    ) -> Result<Headers, Box<RawException>> {
        azure::foundry_headers(self, &request)
    }

    async fn send(
        &self,
        branch: Branch<'_>,
        logging: &mut LoggingState,
    ) -> Result<BranchAnswer, Box<RawException>> {
        match branch {
            Branch::OpenAi(request) => openai::send(self, &request).await,
            Branch::Generic(request) => generic::send(self, &request).await,
            Branch::Azure(request) => azure::send_leaf(self, &request, "azure", logging).await,
            Branch::Foundry(request) => {
                let leaf = azure::foundry_request(&request);
                azure::send_leaf(self, &leaf, "azure_ai", logging).await
            }
            Branch::Bedrock(request) => bedrock::send(self, &request, logging).await,
            Branch::BlackForestLabs(request) => bfl::send(self, &request, logging).await,
            // B044 adds the custom handlers; until then they answer B998's ValueError
            Branch::Custom(request) => Err(not_supported(request.provider, request.model)),
        }
    }
}
