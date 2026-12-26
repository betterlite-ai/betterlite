use std::str::FromStr as _;
use std::time::Duration;

use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, ResolvedModel, resolve};
use betterlite_redact::secret::Redactor;
use indexmap::IndexMap;

use super::super::error::{VideoGenerationCallError, VideoGenerationFailure, failure};
use super::super::logging::{LoggedGeneration, log_call};
use super::super::options::{RequestedOptions, provider_request_params, requested_optional_params};
use super::super::providers::VideoGenerationProviders;
use super::super::{DEFAULT_MODEL, LITELLM_CALL_ID, VideoGenerationRequest};
use super::VideoGenerationCaller;
use crate::api::bfl::edit::media::SuppliedMedia;
use crate::api::video_selection::{VideoConfigTag, get_provider_video_config};
use crate::api::videos_http_transport::video_config::{Headers, Params};

// the resolved provider, its config, the mapped options and the logging object's state, held for the handler call
pub(crate) struct Prepared<'call, Providers: VideoGenerationProviders> {
    pub(crate) model: String,
    pub(crate) provider: String,
    pub(crate) config: &'call Providers::Config,
    pub(crate) source: &'call Providers::Source,
    pub(crate) params: Params,
    pub(crate) extra_headers: Option<Headers>,
    pub(crate) extra_body: Option<Params>,
    pub(crate) timeout: Duration,
}

// LiteLLM's try block from get_llm_provider to the handler call, every step in order
pub(super) fn prepare<'call, Providers, Handler>(
    caller: &'call VideoGenerationCaller<Providers, Handler>,
    request: &mut VideoGenerationRequest,
    logging: &mut LoggingState,
    resolution: &ResolutionContext<'_>,
) -> Result<Prepared<'call, Providers>, VideoGenerationFailure>
where
    Providers: VideoGenerationProviders,
{
    let resolved = resolve_target(request, resolution, &caller.redactor)?;
    let (model, provider) = (resolved.model, resolved.provider.slug().to_owned());
    let tag = video_tag(&model, &provider, &caller.redactor)?;
    let (config, source) =
        config_source(&caller.providers, &tag, &model, &provider, &caller.redactor)?;
    let options = checked_options(request, &tag)
        .map_err(|error| failure(error, Some(&model), Some(&provider), &caller.redactor))?;
    let params = provider_request_params(config, &model, caller.drop_params, &options);
    log_call(
        logging,
        &LoggedGeneration {
            kwargs: &request.kwargs,
            model: &model,
            user: request.user.as_deref(),
            params: &params,
            provider: &provider,
            call_id: call_id(&request.kwargs),
        },
    )
    .map_err(|error| {
        failure(
            VideoGenerationCallError::Logging(error),
            Some(&model),
            Some(&provider),
            &caller.redactor,
        )
    })?;
    let timeout = resolved_timeout(request.timeout, caller.request_timeout)
        .map_err(|error| failure(error, Some(&model), Some(&provider), &caller.redactor))?;
    Ok(Prepared {
        model,
        provider,
        config,
        source,
        params,
        extra_headers: request.extra_headers.clone(),
        extra_body: request.extra_body.clone(),
        timeout,
    })
}

// Validate the reference before the infallible JSON mapper can discard an upload.
fn checked_options(
    request: &mut VideoGenerationRequest,
    tag: &VideoConfigTag,
) -> Result<RequestedOptions, VideoGenerationCallError> {
    let options = requested_optional_params(request)?;
    if matches!(tag, VideoConfigTag::RunwayMl | VideoConfigTag::FalAi)
        && matches!(
            options.video.input_reference,
            Some(SuppliedMedia::Bytes(_) | SuppliedMedia::File(_) | SuppliedMedia::List(_))
        )
    {
        return Err(VideoGenerationCallError::FieldType {
            field: "input_reference",
            expected: "an image URL",
        });
    }
    Ok(options)
}

// get_llm_provider(model=model, custom_llm_provider=..., api_base=None, api_key=None)
fn resolve_target(
    request: &VideoGenerationRequest,
    resolution: &ResolutionContext<'_>,
    redactor: &Redactor,
) -> Result<ResolvedModel, VideoGenerationFailure> {
    let requested_model = request
        .model
        .as_deref()
        .filter(|model| !model.is_empty())
        .unwrap_or(DEFAULT_MODEL);
    resolve(
        &ResolutionRequest {
            model: requested_model,
            // an empty name reaches the resolver like an absent one, the same falsy check LiteLLM makes
            custom_llm_provider: request.custom_llm_provider.as_deref(),
            api_base: None,
            api_key: None,
        },
        resolution,
    )
    .map_err(|error| {
        failure(
            VideoGenerationCallError::Resolution(error),
            Some(requested_model),
            request.custom_llm_provider.as_deref(),
            redactor,
        )
    })
}

// LlmProviders(...) and get_provider_video_config, whose failures get_llm_provider's treatment
fn video_tag(
    model: &str,
    provider: &str,
    redactor: &Redactor,
) -> Result<VideoConfigTag, VideoGenerationFailure> {
    let provider_id = ProviderId::from_str(provider).map_err(|source| {
        failure(
            VideoGenerationCallError::UnknownProvider {
                provider: provider.to_owned(),
                source,
            },
            Some(model),
            Some(provider),
            redactor,
        )
    })?;
    match get_provider_video_config(Some(model), provider_id) {
        Ok(Some(tag)) => Ok(tag),
        Ok(None) => Err(failure(
            VideoGenerationCallError::Unsupported {
                provider: provider.to_owned(),
            },
            Some(model),
            Some(provider),
            redactor,
        )),
        Err(error) => Err(failure(
            VideoGenerationCallError::Selection(error),
            Some(model),
            Some(provider),
            redactor,
        )),
    }
}

// the installed config for the tag; a provider LiteLLM has a config for but betterlite has not built yet
fn config_source<'call, Providers>(
    providers: &'call Providers,
    tag: &VideoConfigTag,
    model: &str,
    provider: &str,
    redactor: &Redactor,
) -> Result<(&'call Providers::Config, &'call Providers::Source), VideoGenerationFailure>
where
    Providers: VideoGenerationProviders,
{
    let Some((config, source)) = providers.video_config(tag) else {
        return Err(failure(
            VideoGenerationCallError::ConfigMissing {
                provider: provider.to_owned(),
            },
            Some(model),
            Some(provider),
            redactor,
        ));
    };
    Ok((config, source))
}

// kwargs.get("litellm_call_id", None): the value rides into litellm_params, and only a string names a call
fn call_id(kwargs: &IndexMap<String, Json>) -> Option<&str> {
    match kwargs.get(LITELLM_CALL_ID) {
        Some(Json::Text(id)) => Some(id),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}

// `timeout or DEFAULT_REQUEST_TIMEOUT`: an explicit zero or none takes B198's request timeout
fn resolved_timeout(
    timeout: Option<f64>,
    request_timeout: Duration,
) -> Result<Duration, VideoGenerationCallError> {
    match timeout {
        Some(seconds) if seconds != 0.0_f64 => Duration::try_from_secs_f64(seconds)
            .map_err(|source| VideoGenerationCallError::Timeout { seconds, source }),
        Some(_) | None => Ok(request_timeout),
    }
}
