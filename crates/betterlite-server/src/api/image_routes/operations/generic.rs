use std::convert::Infallible;
use std::fmt::Display;
use std::sync::{Mutex, PoisonError};

use betterlite_context::media_config_selection::image_generation::ImageGenerationConfigTag;
use betterlite_core::api::image_generation_call::error::provider_failure;
use betterlite_core::api::image_generation_call::operations::{BranchAnswer, GenericRequest};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_error::dispatch::RawException;
use betterlite_http::client_kind::ClientKind;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_models::utf8_text::decode_replacing_invalid;
use betterlite_openai::api::image_contracts::records::ImageResponse;
use betterlite_openai::compatible_wire::header_map;
use betterlite_openai::edenai_common::{EdenAiEnv, RESPONSE_COST_HEADER as COST_HEADER};
use betterlite_openai::edenai_image::media::{MediaPlan, PlanInput, embedded_error_status};
use betterlite_openai::edenai_image::{plan, request_body, transform_response};
use betterlite_openai::image_generation::reply::ImageReplyError;
use betterlite_openai::image_generation::transport::ImageGenerationTransport as _;
use betterlite_openai::openai_base_config::Headers;
use betterlite_provider::api::image_contracts::generation::BaseImageGenerationConfig;
use betterlite_provider::api::image_generation_http::error::ImageGenerationError;
use betterlite_provider::api::image_generation_http::log::{ImageGenerationLogger, PreCallRecord};
use betterlite_provider::api::image_generation_http::{
    ClientSource, ImageGenerationCall, ImageGenerationDeps, ImageGenerationOutcome, prepare,
    send as send_generation,
};
use betterlite_provider::gateway_provider_dispatch::images::eden_transport_status;
use betterlite_provider::regional_host_dispatch::configs::{RegionalImageKind, image_kind};
use http::Method;
use secrecy::ExposeSecret as _;
use url::Url;

use super::super::success::now_seconds;
use super::GenerationSetup;
use super::seam::{
    Kept, RouteImageOperations, SecretNames, config_secrets, looked_up, not_supported, text_param,
};

mod aiml;
mod dashscope;
mod fal;
pub(super) mod openrouter;
mod recraft;
mod runway;
mod stability;

// llm_http_handler.image_generation_handler for the tags whose BaseImageGenerationConfig the route has
pub(super) async fn send(
    operations: &RouteImageOperations<'_>,
    request: &GenericRequest<'_>,
) -> Result<BranchAnswer, Box<RawException>> {
    if matches!(request.config, ImageGenerationConfigTag::EdenAi) {
        return eden_image(operations, request).await;
    }
    if matches!(request.config, ImageGenerationConfigTag::RunwayMl(_)) {
        return runway::send(operations, request).await;
    }
    if let ImageGenerationConfigTag::FalAi(model) = &request.config {
        let config = fal::resolve(operations, request, model).await?;
        return generated(operations, request, &config).await;
    }
    if matches!(request.config, ImageGenerationConfigTag::Stability(_)) {
        let config = stability::resolved_config(operations, request).await?;
        return generated(operations, request, &config).await;
    }
    if matches!(request.config, ImageGenerationConfigTag::Recraft(_)) {
        let config = recraft::resolved_config(operations, request).await?;
        return generated(operations, request, &config).await;
    }
    if matches!(request.config, ImageGenerationConfigTag::Aiml(_)) {
        let config = aiml::resolved_config(operations, request).await?;
        return generated(operations, request, &config).await;
    }
    if matches!(request.config, ImageGenerationConfigTag::OpenRouter(_)) {
        let config = openrouter::resolved_config(operations, request).await?;
        return generated(operations, request, &config).await;
    }
    send_regional(operations, request).await
}

async fn eden_plan(
    setup: &GenerationSetup,
    request: &GenericRequest<'_>,
) -> Result<MediaPlan, Box<RawException>> {
    let api_base = text_param(request.litellm_params, "api_base");
    let key = request
        .api_key
        .filter(|key| !key.expose_secret().is_empty())
        .or(setup.settings.api_key.as_ref());
    let names = SecretNames {
        keys: &["EDENAI_API_KEY"],
        base: "EDENAI_API_BASE",
    };
    let secrets = config_secrets(&setup.secrets, &names, key, api_base).await;
    let found = looked_up(secrets, request.model, request.provider)?;
    plan(&PlanInput {
        model: request.model.unwrap_or_default(),
        api_base,
        api_key: request.api_key,
        env: &EdenAiEnv {
            api_base: found.base.map(|base| base.expose_secret().to_owned()),
            api_key: found.key,
            global_api_key: setup.settings.api_key.clone(),
        },
        headers: &Headers::new(),
    })
    .map_err(|error| eden_failure(request, 401, &error))
}

fn eden_failure(request: &GenericRequest<'_>, code: u16, error: &dyn Display) -> Box<RawException> {
    Box::new(provider_failure(
        code,
        &error.to_string(),
        request.model.unwrap_or_default(),
        request.provider,
        "EdenAIException",
    ))
}

fn eden_post(
    request: &GenericRequest<'_>,
    image: &MediaPlan,
) -> Result<OutboundRequest, Box<RawException>> {
    let options =
        transcode(request.optional_params).map_err(|error| eden_failure(request, 500, &error))?;
    let fields = request_body(request.model.unwrap_or_default(), request.prompt, &options);
    let body = serde_json::to_vec(&fields).map_err(|error| eden_failure(request, 500, &error))?;
    Ok(OutboundRequest {
        method: Method::POST,
        url: Url::parse(&image.url).map_err(|error| eden_failure(request, 500, &error))?,
        query: Vec::new(),
        headers: header_map(&image.headers).map_err(|error| eden_failure(request, 500, &error))?,
        body: RequestBody::Json(body),
        deadline: request.timeout,
    })
}

// Keep the converted reply because ImageResponse omits Eden's optional output and usage fields.
async fn eden_image(
    operations: &RouteImageOperations<'_>,
    request: &GenericRequest<'_>,
) -> Result<BranchAnswer, Box<RawException>> {
    let plan = eden_plan(&operations.calls.generation, request).await?;
    let post = eden_post(request, &plan)?;
    let client = &operations.calls.executor.client;
    let raw = client.generate(post).await.map_err(|error| {
        let message = error.to_string();
        eden_failure(request, eden_transport_status(error), &message)
    })?;
    if raw.status >= 400 {
        let text = decode_replacing_invalid(&raw.body);
        return Err(eden_failure(request, raw.status, &text));
    }
    let image_reply = transform_response(&raw.body, now_seconds()).map_err(|error| {
        let status = if let ImageReplyError::ResponseObject { status, .. } = &error {
            embedded_error_status(*status, &error.to_string()).0
        } else {
            502
        };
        eden_failure(request, status, &error)
    })?;
    *operations
        .kept
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(Kept::Eden(image_reply));
    Ok(BranchAnswer {
        response: ImageResponse::default(),
        hidden_model: None,
    })
}

async fn send_regional(
    operations: &RouteImageOperations<'_>,
    request: &GenericRequest<'_>,
) -> Result<BranchAnswer, Box<RawException>> {
    match image_kind(&request.config) {
        Some(RegionalImageKind::Family(brand)) => {
            let config = dashscope::resolved_config(operations, request, brand).await?;
            generated(operations, request, &config).await
        }
        Some(RegionalImageKind::ModelScope) | None => {
            Err(not_supported(request.provider, request.model))
        }
    }
}

// B2450's prepare and send over a config whose key and base reads the call already answered
async fn generated<Config>(
    operations: &RouteImageOperations<'_>,
    request: &GenericRequest<'_>,
    config: &Config,
) -> Result<BranchAnswer, Box<RawException>>
where
    Config: BaseImageGenerationConfig,
{
    let deps = ImageGenerationDeps {
        config,
        source: &RouteClients {
            client: operations.calls.executor.client.clone(),
        },
        supplied: None,
    };
    let call = ImageGenerationCall {
        model: request.model.unwrap_or_default(),
        prompt: request.prompt,
        optional_params: request.optional_params,
        litellm_params: request.litellm_params,
        extra_headers: None,
        extra_body: None,
        fake_stream: false,
        litellm_metadata: None,
        // the call's own key already went into the config's key check
        api_key: None,
        timeout: request.timeout,
    };
    let prepared = prepare(
        &deps,
        ClientKind::Asynchronous,
        &call,
        &mut UnrecordedPreCall,
    )
    .map_err(|failure| raised(&failure, request))?;
    let outcome = send_generation(prepared)
        .await
        .map_err(|failure| raised(&failure, request))?;
    Ok(received(&operations.kept, request, outcome))
}

fn received(
    slot: &Mutex<Option<Kept>>,
    request: &GenericRequest<'_>,
    outcome: ImageGenerationOutcome,
) -> BranchAnswer {
    let mut kept = slot.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(Kept::Hidden(metadata)) = kept.as_mut() {
        // Generation exposes only the price, and usage.cost takes precedence over a provider header.
        let mut projected = outcome.provider_headers.additional_headers;
        if let Some(price) = projected.shift_remove(COST_HEADER) {
            let headers = &mut metadata.hidden.additional_headers;
            headers.entry(COST_HEADER.to_owned()).or_insert(price);
        }
        metadata.optional_params.clone_from(request.optional_params);
        metadata.optional_params.shift_remove("extra_headers");
    }
    BranchAnswer {
        response: outcome.response,
        hidden_model: None,
    }
}

// the route's one outbound client; no call passes its own, so ssl_verify is the client's own setting
struct RouteClients {
    client: ProxiedClient,
}

impl ClientSource for RouteClients {
    type Client = ProxiedClient;
    type Error = Infallible;

    fn client(&self, _ssl_verify: Option<bool>) -> Result<ProxiedClient, Infallible> {
        Ok(self.client.clone())
    }
}

// B998's log stage already recorded the call on the logging object, and the route keeps no pre-call record of its own
struct UnrecordedPreCall;

impl ImageGenerationLogger for UnrecordedPreCall {
    fn pre_call(&mut self, _record: PreCallRecord<'_>) {}
}

// a status the provider answered keeps its code; anything that failed before or after the send is a 500
fn raised(failure: &ImageGenerationError, request: &GenericRequest<'_>) -> Box<RawException> {
    let model = request.model.unwrap_or_default();
    let status = match failure {
        ImageGenerationError::Provider(provider) => provider.status_code,
        ImageGenerationError::Config(_)
        | ImageGenerationError::Client(_)
        | ImageGenerationError::FieldType { .. }
        | ImageGenerationError::HeadersType
        | ImageGenerationError::HeaderType { .. }
        | ImageGenerationError::RequestUrl { .. }
        | ImageGenerationError::HeaderName { .. }
        | ImageGenerationError::HeaderValue { .. }
        | ImageGenerationError::HeaderText { .. }
        | ImageGenerationError::FormValue { .. }
        | ImageGenerationError::Encode(_) => 500,
    };
    let message = failure.to_string();
    Box::new(provider_failure(
        status,
        &message,
        model,
        request.provider,
        "BaseLLMException",
    ))
}
