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
use secrecy::{ExposeSecret as _, SecretString};
use tokio::time::Instant;

use super::super::success::now_seconds;
use super::seam::{RouteImageOperations, configured_secret};
use crate::api::responses_read_routes::processor::ServerProcessor;

const PROVIDER: &str = "black_forest_labs";
// validate_environment reads BFL_API_KEY, then BLACK_FOREST_LABS_API_KEY, without a key of the call's own
const API_KEY_SECRETS: [&str; 2] = ["BFL_API_KEY", "BLACK_FOREST_LABS_API_KEY"];
const API_BASE_SECRET: &str = "BFL_API_BASE";

// what the BFL config reads beside the call: the configured key and the base it posts to without a base of the call's own
struct Configured {
    key: Option<SecretString>,
    base: String,
}

// bfl_image_generation.image_generation: B1517's submit and poll over the route's pooled client
pub(super) async fn send(
    operations: &RouteImageOperations<'_>,
    request: &BlackForestLabsRequest<'_>,
    logging: &mut LoggingState,
) -> Result<BranchAnswer, Box<RawException>> {
    let params = CallParams::from_dict(request.litellm_params)
        .map_err(|error| failed(&GenerationCallError::from(error), request.model))?;
    let configured = configured(operations, request, &params).await?;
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
    Ok(answered(generated))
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
fn answered(generated: BflImageResponse) -> BranchAnswer {
    let data = generated.data.into_iter().map(|image| ImageData {
        b64_json: image.b64_json,
        revised_prompt: image.revised_prompt,
        url: image.url,
    });
    BranchAnswer {
        response: ImageResponse {
            created: generated.created,
            data: Some(data.collect()),
            usage: None,
        },
        hidden_model: None,
    }
}

// the secrets the config reads only when the call's litellm_params leave the key or the base unset
async fn configured(
    operations: &RouteImageOperations<'_>,
    request: &BlackForestLabsRequest<'_>,
    params: &CallParams,
) -> Result<Configured, Box<RawException>> {
    let model = Some(request.model);
    let own_key = params
        .api_key
        .as_ref()
        .filter(|key| !key.expose_secret().is_empty());
    let key_unset = own_key.is_none();
    let key = configured_secret(operations, key_unset, &API_KEY_SECRETS, model, PROVIDER).await?;
    // an empty environment answers the default base, https://api.bfl.ai
    let (_unset, mut base) =
        RouterSettings::bfl_generation_settings(&BTreeMap::<String, String>::new());
    // validate_environment raises without any key before get_complete_url reads the base
    let keyed = !key_unset || key.is_some();
    let base_unset = keyed && params.api_base.as_deref().is_none_or(str::is_empty);
    let names = [API_BASE_SECRET];
    let found = configured_secret(operations, base_unset, &names, model, PROVIDER).await?;
    if let Some(secret) = found {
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
