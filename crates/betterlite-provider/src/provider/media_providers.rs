mod reply;

use betterlite_core::api::fal::images::settings::FalImageSettings;
use betterlite_core::api::fal::vision_chat::error::FalAIError;
use betterlite_core::api::fal::vision_chat::headers::{complete_url, validate_environment};
use betterlite_core::api::fal::vision_chat::optional_params::{
    Params, SUPPORTED_OPENAI_PARAMS, map_openai_params,
};
use betterlite_core::api::fal::vision_chat::request::transform_request;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::decisions::Json;
use betterlite_openai::compatible_wire::header_map;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use http::{HeaderMap, Method};
use secrecy::ExposeSecret as _;
use std::collections::BTreeMap;
use std::sync::Arc;
use url::Url;

use crate::operation::{
    ChatOperation, OperationError, OperationRequest, OperationResult, RequestKind,
};
use crate::prepared::body::headers::supplied_error;
use crate::prepared::body::{chat_request_fields, convert, listed_parameters, parameter_policy};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedRequest, Upstream};
use crate::provider::Adapter;
use crate::provider::credentials::read_failure;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use crate::transform_retry::TransformRetry;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaProviders {
    Fal,
    Forest,
    Recraft,
    Runway,
    Topaz,
}

#[derive(Debug, Clone)]
pub struct FalPrepared {
    pub(crate) chat: PreparedChat,
    pub(crate) messages: Json,
    pub(crate) model: String,
    pub(crate) runtime: Option<Arc<RegionalRuntime>>,
}

fn unavailable() -> OperationError {
    OperationError::UnavailableAdapter {
        provider: MediaProviders::NAME.to_owned(),
    }
}

fn rejected(error: &FalAIError) -> OperationError {
    let mut headers = HeaderMap::new();
    // An invalid provider field must not suppress the other response headers.
    for (name, value) in error.headers().into_iter().flatten() {
        let field = BTreeMap::from([(name.clone(), value.clone())]);
        if let Ok(valid) = header_map(&field) {
            headers.extend(valid);
        }
    }
    OperationError::Provider {
        response: Box::new(UpstreamResponse {
            status: error.status().unwrap_or(500),
            headers,
            body: error.to_string().into_bytes(),
        }),
    }
}

impl Adapter for MediaProviders {
    const NAME: &'static str = "media_providers";
    fn from_slug(slug: &str) -> Option<Self> {
        match slug {
            "fal_ai" => Some(Self::Fal),
            "black_forest_labs" => Some(Self::Forest),
            "recraft" => Some(Self::Recraft),
            "runwayml" => Some(Self::Runway),
            "topaz" => Some(Self::Topaz),
            _ => None,
        }
    }

    async fn credentials<'call>(
        &'call self,
        request: &'call OperationRequest,
        deployment: &'call mut Deployment,
    ) -> Result<(), OperationError> {
        if *self != Self::Fal
            || !matches!(request.kind(), RequestKind::Chat(chat) if !chat.request.stream)
        {
            return Ok(());
        }
        if let Some(inputs) = &deployment.legacy {
            if !inputs.key_configured || deployment.api_key.is_none() {
                deployment.api_key.clone_from(&inputs.settings.api_key);
            }
            if !inputs.base_configured {
                deployment.api_base.clear();
            }
        }
        if let Some(runtime) = &deployment.regional {
            if deployment.api_key.is_none() {
                deployment.api_key = runtime
                    .secrets
                    .secret_text("FAL_AI_API_KEY")
                    .await
                    .map_err(read_failure)?;
            }
            if deployment.api_base.is_empty() {
                deployment.api_base = runtime
                    .secrets
                    .secret_text("FAL_AI_API_BASE")
                    .await
                    .map_err(read_failure)?
                    .map_or_else(String::new, |base| base.expose_secret().to_owned());
            }
        }
        Ok(())
    }

    fn prepare(
        &self,
        request: &OperationRequest,
        deployment: &Deployment,
        _catalog: &CatalogCapabilities,
    ) -> Result<PreparedRequest, OperationError> {
        if *self != Self::Fal {
            return Err(unavailable());
        }
        match request.kind() {
            RequestKind::Chat(chat) if !chat.request.stream => prepare(chat, deployment),
            RequestKind::Stream(_) | RequestKind::Chat(_) => {
                Err(rejected(&FalAIError::StreamingUnsupported))
            }
            RequestKind::Other | RequestKind::Embedding(_) => Err(unavailable()),
        }
    }

    async fn execute(
        &self,
        client: &ProxiedClient,
        prepared: &PreparedRequest,
        _deployment: &Deployment,
    ) -> Result<Upstream, OperationError> {
        let (Self::Fal, PreparedRequest::Fal(plan)) = (self, prepared) else {
            return Err(unavailable());
        };
        plan.chat.send(client, false).await
    }

    fn decode(
        &self,
        prepared: &PreparedRequest,
        upstream: Upstream,
    ) -> Result<OperationResult, OperationError> {
        let (Self::Fal, PreparedRequest::Fal(plan), Upstream::Buffered(raw)) =
            (self, prepared, upstream)
        else {
            return Err(unavailable());
        };
        reply::decode(plan, raw)
    }
}

fn prepare(
    chat: &ChatOperation,
    deployment: &Deployment,
) -> Result<PreparedRequest, OperationError> {
    let fields = chat_request_fields(&chat.request)?;
    let mapping = listed_parameters(
        &fields.params,
        &SUPPORTED_OPENAI_PARAMS,
        &chat.model,
        deployment,
    )?;
    let (policy, _call_drop) = parameter_policy(&fields.params, deployment)?;
    let options = map_openai_params(
        &convert(mapping.standard)?,
        Params::new(),
        &chat.model,
        policy.drop_params,
    )
    .map_err(|error| rejected(&error))?;
    let request =
        transform_request(&chat.request.messages, &options).map_err(|error| rejected(&error))?;
    let body = serde_json::to_vec(&request).map_err(|source| OperationError::Encode { source })?;
    Ok(PreparedRequest::Fal(Box::new(FalPrepared {
        chat: PreparedChat {
            http: http(chat, deployment, body)?,
            retry: TransformRetry::DISABLED,
            client_model: chat.request.model.clone(),
        },
        messages: convert(fields.messages)?,
        model: chat.model.clone(),
        runtime: deployment.regional.as_ref().map(Arc::clone),
    })))
}

fn http(
    chat: &ChatOperation,
    deployment: &Deployment,
    body: Vec<u8>,
) -> Result<PreparedHttp, OperationError> {
    let settings = FalImageSettings::default();
    let mut supplied = chat
        .request
        .supplied_headers()
        .map_err(supplied_error)?
        .or_else(|| {
            deployment
                .legacy
                .as_ref()
                .map(|inputs| inputs.settings.headers.clone())
        })
        .unwrap_or_default();
    supplied.retain(|name, _value| !name.eq_ignore_ascii_case("authorization"));
    let headers = validate_environment(&settings, &supplied, deployment.api_key.as_ref())
        .map_err(|error| rejected(&error))?;
    let url = complete_url(&settings, Some(&deployment.api_base), &chat.model);
    Ok(PreparedHttp {
        method: Method::POST,
        url: Url::parse(&url).map_err(|_invalid| unavailable())?,
        headers: header_map(&headers).map_err(|_invalid| unavailable())?,
        body,
        deadline: deployment.timeout,
        body_limit: None,
    })
}

mod tests;
