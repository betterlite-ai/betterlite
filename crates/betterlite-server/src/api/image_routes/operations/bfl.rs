use std::collections::BTreeMap;

use betterlite_config::types::RouterSettings;
use betterlite_core::api::bfl::generation::BflImageResponse;
use betterlite_core::api::bfl::generation_call::error::GenerationCallError;
use betterlite_core::api::bfl::generation_call::params::CallParams;
use betterlite_core::api::bfl::generation_call::prepare::PreparedGeneration;
use betterlite_core::api::bfl::generation_call::{
    GenerationCall, GenerationExecutor, prepare_call,
};
use betterlite_core::api::bfl::poll::{MonotonicClock, TokioSleeper};
use betterlite_core::api::image_generation_call::error::provider_failure;
use betterlite_core::api::image_generation_call::operations::{
    BlackForestLabsRequest, BranchAnswer,
};
use betterlite_error::dispatch::RawException;
use betterlite_http::client_kind::SuppliedClient;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::api::image_contracts::records::{ImageData, ImageResponse};
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::time::Instant;

use super::super::success::now_seconds;
use super::seam::{RouteImageOperations, looked_up};
use crate::api::responses_read_routes::processor::ServerProcessor;

const PROVIDER: &str = "black_forest_labs";
// validate_environment reads BFL_API_KEY, then BLACK_FOREST_LABS_API_KEY, without a key of the call's own
const API_KEY_SECRETS: [&str; 2] = ["BFL_API_KEY", "BLACK_FOREST_LABS_API_KEY"];
const API_BASE_SECRET: &str = "BFL_API_BASE";

// what the BFL config reads beside the call: the configured key and the base it posts to without a base of the call's own
pub(in crate::api::image_routes) struct Configured {
    pub(in crate::api::image_routes) key: Option<SecretString>,
    pub(in crate::api::image_routes) base: String,
}

// bfl_image_generation.image_generation: B1517's submit and poll over the route's pooled client
pub(super) async fn send(
    operations: &RouteImageOperations<'_>,
    request: &BlackForestLabsRequest<'_>,
    logging: &mut LoggingState,
) -> Result<BranchAnswer, Box<RawException>> {
    let params = CallParams::from_dict(request.litellm_params)
        .map_err(|error| failed(&GenerationCallError::from(error), request.model))?;
    let secrets = &operations.calls.generation.secrets;
    let configured = looked_up(
        configured(secrets, &params).await,
        Some(request.model),
        PROVIDER,
    )?;
    let extra_headers: Vec<(String, String)> = request
        .extra_headers
        .into_iter()
        .flatten()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let call = GenerationCall {
        model: request.model,
        prompt: request.prompt,
        optional_params: request.optional_params,
        params,
        extra_headers: &extra_headers,
        timeout: Some(request.timeout),
        aimg_generation: request.asynchronous,
        configured_key: configured.key.as_ref(),
        configured_base: &configured.base,
        now_seconds: now_seconds(),
    };
    let mut log = LogContext {
        state: logging,
        env: &ServerProcessor::env(&operations.calls.executor.redactor),
    };
    let prepared = prepare_call(&call, &mut log).map_err(|error| failed(&error, request.model))?;
    let generated = executed(operations, &call, &prepared)
        .await
        .map_err(|error| failed(&error, request.model))?;
    Ok(BranchAnswer {
        response: bfl_images(generated),
        hidden_model: None,
    })
}

// B1517's executor over the route's pooled client, polling on the tokio clock; no call hands in a client of its own
async fn executed(
    operations: &RouteImageOperations<'_>,
    call: &GenerationCall<'_>,
    prepared: &PreparedGeneration,
) -> Result<BflImageResponse, GenerationCallError> {
    GenerationExecutor {
        provider: &operations.calls.executor.client,
        clock: &MonotonicClock {
            origin: Instant::now(),
        },
        sleeper: &TokioSleeper,
    }
    .image_generation(
        call,
        prepared,
        None::<SuppliedClient<'_, ProxiedClient>>,
        Vec::new(),
    )
    .await
}

// the BFL result stands in for the ImageResponse the handler fills: its created stamp and the image URLs
pub(in crate::api::image_routes) fn bfl_images(generated: BflImageResponse) -> ImageResponse {
    let data = generated.data.into_iter().map(|image| ImageData {
        b64_json: image.b64_json,
        revised_prompt: image.revised_prompt,
        url: image.url,
    });
    ImageResponse {
        created: generated.created,
        data: Some(data.collect()),
        usage: None,
    }
}

// the secrets the generation and edit configs read only when the call's litellm_params leave the key or the base unset
pub(in crate::api::image_routes) async fn configured(
    secrets: &LiveSecrets,
    params: &CallParams,
) -> Result<Configured, SecretLookupError> {
    let key_unset = params
        .api_key
        .as_ref()
        .is_none_or(|key| key.expose_secret().is_empty());
    let key = if key_unset {
        secrets.first_str(&API_KEY_SECRETS).await?
    } else {
        None
    };
    // an empty environment answers the default base, https://api.bfl.ai
    let (_unset, mut base) =
        RouterSettings::bfl_generation_settings(&BTreeMap::<String, String>::new());
    // validate_environment raises without any key before get_complete_url reads the base
    let keyed = !key_unset || key.is_some();
    if keyed
        && params.api_base.as_deref().is_none_or(str::is_empty)
        && let Some(secret) = secrets.secret_str(API_BASE_SECRET).await?
    {
        secret.expose_secret().clone_into(&mut base);
    }
    Ok(Configured { key, base })
}

// every failure is LiteLLM's BlackForestLabsError with the status its step raised, and a 500 where the step has none
fn failed(error: &GenerationCallError, model: &str) -> Box<RawException> {
    Box::new(provider_failure(
        error.status().unwrap_or(500),
        &error.to_string(),
        model,
        PROVIDER,
        "BlackForestLabsError",
    ))
}
