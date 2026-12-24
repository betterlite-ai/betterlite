use betterlite_core::api::image_generation_call::error::{provider_failure, value_failure};
use betterlite_core::api::image_generation_call::operations::{BranchAnswer, GenericRequest};
use betterlite_error::dispatch::RawException;
use betterlite_http::client_kind::ClientKind;
use betterlite_models::decisions::Json;
use betterlite_openai::api::image_contracts::records::{ImageHeaders, ImageParams, ImageResponse};
use betterlite_openai::dashscope_family::DashscopeFamily;
use betterlite_openai::dashscope_image::error::DashscopeImageError;
use betterlite_openai::dashscope_image::params::SUPPORTED_OPENAI_PARAMS;
use betterlite_openai::dashscope_image::reply::decode_dashscope_image_reply;
use betterlite_openai::dashscope_image::request as dashscope_request;
use betterlite_openai::dashscope_image::{DashscopeImageConfig, explicit_image_base};
use betterlite_provider::api::image_contracts::error::ImageContractError;
use betterlite_provider::api::image_contracts::generation::{
    BaseImageGenerationConfig, ImageGenerationReply, ImageGenerationRequest,
};
use betterlite_provider::api::image_contracts::shared::{ImageEnvironment, ImageUrlRequest};
use betterlite_provider::api::image_generation_http::{
    ImageGenerationCall, ImageGenerationDeps, prepare, send as send_generation,
};
use betterlite_provider::regional_host_dispatch::configs::{
    ImageSecretAnswers, RegionalImageConfig, RegionalImageKind,
};
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use secrecy::ExposeSecret as _;

use super::super::super::success::now_seconds;
use super::super::seam::{RouteImageOperations, unwired};
use super::{RouteClients, UnrecordedPreCall, raised};

#[derive(Debug, thiserror::Error)]
enum DashscopeGenerationError {
    #[error(transparent)]
    Contract(#[from] ImageContractError),
    #[error(transparent)]
    Image(#[from] DashscopeImageError),
}

// B8172's config behind B2450's handler, holding the key and image base the call's own reads answered
struct DashscopeGeneration {
    config: DashscopeImageConfig,
}

impl BaseImageGenerationConfig for DashscopeGeneration {
    type Error = DashscopeGenerationError;

    fn get_supported_openai_params(&self, _model: &str) -> Vec<String> {
        SUPPORTED_OPENAI_PARAMS
            .iter()
            .map(|name| (*name).to_owned())
            .collect()
    }

    // B998 ran the route's DashScope mapper before the handler, and the handler never maps again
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
        self.config.complete_url(request.api_base)
    }

    fn validate_environment(&self, request: ImageEnvironment<'_>) -> ImageHeaders {
        let api_key = request.api_key.map(|key| key.expose_secret());
        // the missing key was raised before the handler ran, so the config always holds a key here
        match self.config.validate_environment(api_key, request.headers) {
            Ok(headers) => headers,
            Err(_missing) => request.headers.clone(),
        }
    }

    // ast-grep-ignore: no-long-names
    fn transform_image_generation_request(
        &self,
        request: ImageGenerationRequest<'_>,
    ) -> Result<ImageParams, Self::Error> {
        // ast-grep-ignore: no-long-names
        Ok(dashscope_request::transform_image_generation_request(
            request.model,
            request.prompt,
            request.optional_params,
        ))
    }

    // ast-grep-ignore: no-long-names
    fn transform_image_generation_response(
        &self,
        reply: ImageGenerationReply<'_>,
    ) -> Result<ImageResponse, Self::Error> {
        let raw = reply.raw_response;
        let images = decode_dashscope_image_reply(&raw.body, raw.status_code, &raw.headers)?;
        reply.model_response.data = Some(images);
        // ImageResponse() stamps its creation time, which B2450's empty target leaves at zero
        reply.model_response.created = now_seconds();
        Ok(reply.model_response.clone())
    }
}

// the DashScope family's generic arm: its key and base reads, then B2450's prepare and send
pub(super) async fn send(
    operations: &RouteImageOperations<'_>,
    request: &GenericRequest<'_>,
    brand: DashscopeFamily,
) -> Result<BranchAnswer, Box<RawException>> {
    let config = resolved_config(operations, request, brand).await?;
    let deps = ImageGenerationDeps {
        config: &DashscopeGeneration { config },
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
        // the call's own key already sits in the config, the first in the chain it reads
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
    Ok(BranchAnswer {
        response: outcome.response,
        hidden_model: None,
    })
}

// validate_environment reads the key chain first and raises without it; get_complete_url then reads the base it needs
async fn resolved_config(
    operations: &RouteImageOperations<'_>,
    request: &GenericRequest<'_>,
    brand: DashscopeFamily,
) -> Result<DashscopeImageConfig, Box<RawException>> {
    let kind = RegionalImageKind::Family(brand);
    let names = kind.secret_names();
    let key = match request
        .api_key
        .filter(|key| !key.expose_secret().is_empty())
    {
        Some(key) => Some(key.clone()),
        None => looked_up(operations.secrets.first_str(names.keys).await, request)?,
    };
    let answers = ImageSecretAnswers { key, base: None };
    let RegionalImageConfig::DashscopeFamily(mut config) = kind.config(answers) else {
        return Err(unwired(request.provider, request.model));
    };
    if let Err(missing) = config.validate_environment(None, &ImageHeaders::new()) {
        let message = missing.to_string();
        return Err(Box::new(value_failure(
            &message,
            request.model,
            Some(request.provider),
        )));
    }
    let given_base = match request.litellm_params.get("api_base") {
        Some(Json::Text(base)) => Some(base.as_str()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    };
    if explicit_image_base(given_base).is_none() {
        let base = looked_up(operations.secrets.secret_str(names.base).await, request)?;
        config.identity.env_image_base = base.map(|value| value.expose_secret().to_owned());
    }
    Ok(config)
}

// a failed secret manager read surfaces as the call's failure, the way get_secret_str raises
fn looked_up<Answer>(
    answer: Result<Answer, SecretLookupError>,
    request: &GenericRequest<'_>,
) -> Result<Answer, Box<RawException>> {
    answer.map_err(|source| {
        let message = source.to_string();
        Box::new(provider_failure(
            500,
            &message,
            request.model.unwrap_or_default(),
            request.provider,
            "Exception",
        ))
    })
}
