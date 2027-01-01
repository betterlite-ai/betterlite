use std::num::TryFromIntError;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_model_lists::parameters::CREDENTIAL_FIELDS;
use betterlite_config::types::ModelDeployment;
use betterlite_context::owned_parameter_names::is_litellm_owned_kwarg;
use betterlite_core::api::image_generation_call::operations::GenericRequest;
use betterlite_core::api::request_intake::controls::UNTRUSTED_ROOT_CONTROL_FIELDS;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::cost::image_dispatch::policy::ImageResponseView;
use betterlite_core::cost::recording::{CostRequest, answer_parts::AnswerParts};
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_error::dispatch::RawException;
use betterlite_models::decisions::Json;
use betterlite_models::image_cost::ImageUsageView;
use betterlite_models::image_cost::pricing::{flat_image_cost, resolve_image_model_info};
use betterlite_models::image_cost::usage::{ImageUsageCostRequest, image_usage_cost};
use betterlite_openai::api::image_contracts::records::{ImageHeaders, ImageParams, ImageResponse};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openrouter_chat::error::OpenRouterError;
use betterlite_openai::openrouter_image::generation::{
    complete_url, request_body, transform_response, validate_environment,
};
use betterlite_openai::openrouter_image::shared::{
    ImageHiddenParams, SUPPORTED_PARAMS, resolved_key,
};
use betterlite_openai::request::is_credential_header;
use betterlite_provider::api::image_contracts::error::ImageContractError;
use betterlite_provider::api::image_contracts::generation::{
    BaseImageGenerationConfig, ImageGenerationReply, ImageGenerationRequest,
};
use betterlite_provider::api::image_contracts::shared::{ImageEnvironment, ImageUrlRequest};
use betterlite_provider::studio_dispatch::MODEL_PREFIX;
use betterlite_redact::setting_redaction::is_secret_setting;
use betterlite_router::router_runtime_settings::UPDATABLE_ROUTER_SETTINGS;
use chrono::Utc;
use rust_decimal::Decimal;
use serde_json::Number;

use super::super::super::{Incoming, error, success::ImageMetadata};
use super::super::seam::{Kept, RouteImageOperations, configured_secret, outbound_base};
use crate::app::inference::router_completion::router_completion;
use crate::state::ServerState;

#[derive(Debug, thiserror::Error)]
pub(in crate::api::image_routes::operations) enum OpenRouterCallError {
    #[error(transparent)]
    Contract(#[from] ImageContractError),
    #[error(transparent)]
    Reply(#[from] OpenRouterError),
    #[error("the clock's {0} seconds do not fit a timestamp")]
    Clock(u64, #[source] TryFromIntError),
}

// OpenRouterImageGenerationConfig behind B2450's handler; its reply's hidden params wait in kept for the route's cost header
pub(in crate::api::image_routes::operations) struct OpenRouterGeneration<'call> {
    pub(in crate::api::image_routes::operations) entry: Option<&'call ModelDeployment>,
    pub(in crate::api::image_routes::operations) auth: ImageHeaders,
    pub(in crate::api::image_routes::operations) kept: &'call Mutex<Option<Kept>>,
    // ChatExecutor's clock, in Unix seconds
    pub(in crate::api::image_routes::operations) clock: fn() -> u64,
}

impl BaseImageGenerationConfig for OpenRouterGeneration<'_> {
    type Error = OpenRouterCallError;

    fn get_supported_openai_params(&self, _model: &str) -> Vec<String> {
        Vec::from(SUPPORTED_PARAMS.map(str::to_owned))
    }

    // B998 ran the route's OpenRouter mapper before the handler, and the handler never maps again
    fn map_openai_params(
        &self,
        _non_default_params: &ImageParams,
        optional_params: ImageParams,
        _model: &str,
        _drop_params: bool,
    ) -> ImageParams {
        optional_params
    }

    fn get_complete_url(&self, request: ImageUrlRequest<'_>) -> String {
        let base = request.api_base.map(|url| outbound_base(self.entry, url));
        complete_url(base.as_deref())
    }

    fn validate_environment(&self, request: ImageEnvironment<'_>) -> ImageHeaders {
        let mut headers = request.headers.clone();
        headers.retain(|name, _| !name.eq_ignore_ascii_case("authorization"));
        headers.extend(self.auth.clone());
        headers
    }

    // ast-grep-ignore: no-long-names
    fn transform_image_generation_request(
        &self,
        request: ImageGenerationRequest<'_>,
    ) -> Result<ImageParams, Self::Error> {
        let mut body = request_body(request.model, request.prompt, request.optional_params);
        if let Some(Json::Object(headers)) = body.get_mut("extra_headers") {
            headers.retain(|name, _| !is_credential_header(&name.to_ascii_lowercase()));
        }
        Ok(body)
    }

    // ast-grep-ignore: no-long-names
    fn transform_image_generation_response(
        &self,
        reply: ImageGenerationReply<'_>,
    ) -> Result<ImageResponse, Self::Error> {
        let mut model_response = reply.model_response.clone();
        // ImageResponse() stamps its creation time, which B2450's empty target leaves at zero
        let seconds = (self.clock)();
        model_response.created =
            i64::try_from(seconds).map_err(|source| OpenRouterCallError::Clock(seconds, source))?;
        let empty = ImageHiddenParams::default();
        let (response, hidden) =
            transform_response(reply.raw_response, model_response, empty, reply.model)?;
        *self.kept.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(Kept::Hidden(ImageMetadata {
                hidden,
                optional_params: ImageParams::new(),
            }));
        Ok(response)
    }
}

// validate_environment takes the call's key, then litellm.api_key, then OPENROUTER_API_KEY, and sends Bearer None without any
pub(super) async fn resolved_config<'call>(
    operations: &'call RouteImageOperations<'_>,
    request: &GenericRequest<'_>,
) -> Result<OpenRouterGeneration<'call>, Box<RawException>> {
    let global_key = operations.calls.generation.settings.api_key.as_ref();
    let unset = resolved_key([request.api_key, global_key, None]).is_none();
    let names = ["OPENROUTER_API_KEY"];
    let secret = configured_secret(operations, unset, &names, request.model, request.provider);
    let headers = ImageHeaders::new();
    let auth = validate_environment(headers, request.api_key, global_key, secret.await?.as_ref());
    Ok(OpenRouterGeneration {
        entry: operations.entry,
        auth,
        kept: &operations.kept,
        clock: operations.calls.executor.clock,
    })
}

impl Incoming {
    // Config rows and the executor's deployments have the same order, including fallback targets.
    pub(in crate::api::image_routes) fn deployment_slot(
        &self,
        deployment: &ChatDeployment,
    ) -> Option<(&ServerState, usize)> {
        let server = self.parts.extensions.get::<Arc<ServerState>>()?;
        let deployments = &server.executor.deployments;
        let slot = deployments
            .iter()
            .position(|row| row.model_id == deployment.model_id)?;
        Some((server, slot))
    }

    // An OpenRouter edit may fall back to Studio. The generic price policy has no Gemini edit adapter.
    pub(in crate::api::image_routes) fn studio_edit_cost(
        server: &ServerState,
        slot: usize,
        model: &str,
        bill: &CostRequest<'_>,
    ) -> Option<Decimal> {
        let parts = AnswerParts::read(bill).ok()?;
        let image = parts.completion_args(bill).charge.response.image;
        let ImageResponseView::Image(response) = image.response else {
            return None;
        };
        let service = server.cost_service.service.as_ref().ok()?;
        let lookup = service.lookup.load();
        let sections = &server.config.sections;
        let prices = &sections.deployment_pricing_params;
        let entry = sections.quality_router.deployments.get(slot);
        let row =
            prices.configured_prices(slot, entry.and_then(|rate| rate.input_cost_per_token))?;
        let rates = transcode(&row).ok()?;
        let provider = bill.custom_llm_provider;
        let info = resolve_image_model_info(model, provider, Some(&rates), &lookup).ok()?;
        if let Some(ImageUsageView::Image(usage)) = &response.usage {
            let request = ImageUsageCostRequest {
                model,
                custom_llm_provider: provider,
                model_info: Some(&info),
                usage,
                moment: Utc::now(),
            };
            if let Some(cost) = image_usage_cost(&request, &lookup, &service.database).ok()? {
                return Some(cost);
            }
        }
        flat_image_cost(Some(&info), response.image_count).ok()
    }

    fn router_defaults(&self, edit: bool) -> Result<ImageParams, ImageRouteFailure> {
        let mut defaults = ImageParams::new();
        // Edit attempts already carry the router's arguments.
        let server = self.parts.extensions.get::<Arc<ServerState>>();
        if let Some(active) = server.filter(|state| {
            let timeouts = &state.config.sections.routing_timeouts;
            !edit && !timeouts.default_litellm_params.is_empty()
        }) {
            let router = router_completion(active)
                .map_err(|source| error::provider_failure(500, source.to_string()))?;
            router
                .completion
                .update_kwargs_with_default_litellm_params(&mut defaults, "metadata")
                .map_err(|source| error::provider_failure(500, source.to_string()))?;
        }
        Ok(defaults)
    }

    pub(in crate::api::image_routes) fn apply_defaults(
        &self,
        deployment: &ChatDeployment,
        options: &mut ImageParams,
        edit: bool,
    ) -> Result<(), ImageRouteFailure> {
        let model = &deployment.litellm_model;
        if !(model.starts_with("openrouter/") || edit && model.starts_with(MODEL_PREFIX)) {
            return Ok(());
        }
        let mut router = self.router_defaults(edit)?;
        router.retain(|name, _| {
            matches!(options.get(name), None | Some(Json::Null)) && provider_default(name)
        });
        options.extend(router);
        let mut fill = |name: &str, default: Option<Json>| {
            if matches!(options.get(name), None | Some(Json::Null))
                && let Some(value) = default
            {
                options.insert(name.to_owned(), value);
            }
        };
        apply_image_fields(deployment, edit, &mut fill);
        let policy = &deployment.drop_policy;
        fill("drop_params", policy.drop_params.map(Json::Bool));
        let names = &policy.additional_drop_params;
        let keys = (!names.is_empty())
            .then(|| Json::List(names.iter().cloned().map(Json::Text).collect()));
        fill("additional_drop_params", keys);
        let loaded = self.deployment_slot(deployment).and_then(|(server, slot)| {
            let config = &server.config;
            let identity = &config.sections.deployment_identity;
            identity.loaded_params(&config.document, slot)
        });
        let mut fields = loaded.unwrap_or_default();
        for name in ["response_format", "extra_headers", "headers"] {
            if edit || name != "headers" {
                fill(name, fields.shift_remove(name));
            }
        }
        Ok(())
    }
}

// The _token_ids suffix describes model vocabulary. Its prefix can still name a credential.
fn provider_default(name: &str) -> bool {
    let reserved = "model prompt messages modalities base_url default_headers deployment_id organization \
                    user_config router_settings router_settings_override specific_deployment \
                    model_group model_id litellm_params provider_config content_policy_fallbacks";
    let lower = name.to_ascii_lowercase();
    let key = lower.as_str();
    !reserved.split_whitespace().any(|field| field == key)
        && !CREDENTIAL_FIELDS.contains(&key)
        && !UNTRUSTED_ROOT_CONTROL_FIELDS.contains(&key)
        && !UPDATABLE_ROUTER_SETTINGS.contains(&key)
        && !is_litellm_owned_kwarg(key)
        && (key == "prompt_cache_key" || !is_secret_setting(key.trim_end_matches("_token_ids")))
}

fn apply_image_fields<Fill>(deployment: &ChatDeployment, edit: bool, fill: &mut Fill)
where
    Fill: FnMut(&str, Option<Json>),
{
    let params = &deployment.request_params;
    fill("n", params.choice_count.map(Number::from).map(Json::Number));
    fill("user", params.user.clone().map(Json::Text));
    fill("size", params.size.clone().map(Json::Text));
    fill("quality", params.quality.clone().map(Json::Text));
    fill("imageConfig", params.image_config.clone());
    if edit {
        return;
    }
    fill("seed", params.seed.map(Number::from).map(Json::Number));
    for (name, value) in [
        ("temperature", &params.temperature),
        ("top_p", &params.top_p),
        ("presence_penalty", &params.presence_penalty),
        ("frequency_penalty", &params.frequency_penalty),
    ] {
        fill(name, value.clone().map(Json::Number));
    }
    fill("style", params.style.clone().map(Json::Text));
    fill("tools", params.tools.clone());
    fill("web_search_options", params.web_search_options.clone());
}
