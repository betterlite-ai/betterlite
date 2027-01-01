use std::fmt;
use std::time::Duration;

use betterlite_config::sections::compatible_provider_settings::DEFAULT_COMETAPI_API_BASE;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_logging::logging_pre_post::env::PrePostEnv;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::cometapi_wire::embed::{
    complete_url, transform_embedding_request, validate_environment,
};
use betterlite_openai::compatible_embedding::error::EmbeddingError;
use betterlite_openai::compatible_embedding::{
    EmbeddingCall, EmbeddingPlan, Mode, finish_embedding, plan_embedding, request_body,
    send_embedding,
};
use betterlite_openai::compatible_wire::{self, EndpointType, header_map};
use betterlite_openai::embedding::EmbeddingResponse;
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::request::passthrough_headers;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object};
use http::Method;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Serialize;
use serde::de::Error as _;
use url::Url;

use crate::compatible_providers::error::BindingError;
use crate::openai_dispatch::{EMBEDDING_BODY_LIMIT, compose::NEVER_SENT};
use crate::operation::{EmbeddingOperation, OperationError};
use crate::prepared::body::{convert, headers::supplied_error, parse};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedRequest, Upstream};
use crate::transform_retry::TransformRetry;

pub(crate) mod credentials;
mod tests;

#[derive(Debug, thiserror::Error)]
pub enum CompatibleEmbeddingError {
    #[error(transparent)]
    Operation(#[from] OperationError),
    #[error(transparent)]
    Url(url::ParseError),
    #[error(transparent)]
    Encode(serde_json::Error),
    #[error(transparent)]
    Header(http::Error),
    #[error("the embedding endpoint answered with a stream")]
    Streamed,
}

// main.py's openai_like, llamafile and lm_studio arm: all three share this handler, over the base and key their credential stage left
pub struct SharedEmbedding<'source> {
    pub model: &'source str,
    pub input: &'source Json,
    pub api_base: Option<&'source str>,
    pub api_key: Option<&'source SecretString>,
    pub optional_params: &'source IndexMap<String, Json>,
    pub headers: Option<&'source Headers>,
    pub custom_endpoint: bool,
    pub timeout: Duration,
    pub mode: Mode,
}

impl SharedEmbedding<'_> {
    #[must_use]
    pub fn handler_call(&self) -> EmbeddingCall {
        let mut options = self.optional_params.clone();
        if let Some(headers) = self.headers.filter(|headers| !headers.is_empty()) {
            let extra = headers
                .iter()
                .map(|(name, value)| (name.clone(), Json::Text(value.clone())))
                .collect();
            options.insert(String::from("extra_headers"), Json::Object(extra));
        }
        EmbeddingCall {
            model: self.model.to_owned(),
            input: self.input.clone(),
            api_key: self.api_key.cloned(),
            api_base: self.api_base.map(str::to_owned),
            options,
            headers: None,
            custom_endpoint: self.custom_endpoint,
            timeout: self.timeout,
            mode: self.mode,
        }
    }
}

fn openai_like_call(
    operation: &EmbeddingOperation,
    deployment: &Deployment,
) -> Result<EmbeddingCall, OperationError> {
    let request = &operation.request;
    let headers =
        passthrough_headers(&request.passthrough, None, [None, None]).map_err(supplied_error)?;
    let mut options: IndexMap<String, Json> = convert(request)?;
    for name in NEVER_SENT.split(' ').chain(["model", "input"]) {
        options.shift_remove(name);
    }
    let call = SharedEmbedding {
        model: &operation.model,
        input: &convert(&request.input)?,
        api_base: Some(deployment.api_base.as_str()).filter(|base| !base.is_empty()),
        api_key: deployment.api_key.as_ref(),
        optional_params: &options,
        headers: Some(&headers),
        custom_endpoint: false,
        timeout: deployment.timeout,
        mode: Mode::Async,
    }
    .handler_call();
    Ok(call)
}

pub(crate) fn openai_like_embedding(
    operation: &EmbeddingOperation,
    deployment: &Deployment,
) -> Result<PreparedRequest, OperationError> {
    let call = openai_like_call(operation, deployment)?;
    let (url, auth) = compatible_wire::validate_environment(
        call.api_key.as_ref(),
        call.api_base.as_deref(),
        EndpointType::Embeddings,
        call.headers,
        call.custom_endpoint,
    )
    .map_err(|error| supplied_error(serde_json::Error::custom(error)))?;
    let data = request_body(call.model, &call.input, call.options);
    let http = PreparedHttp {
        method: Method::POST,
        url: Url::parse(&url).map_err(BindingError::from)?,
        headers: header_map(&auth).map_err(BindingError::from)?,
        body: serde_json::to_vec(&data).map_err(|source| OperationError::Encode { source })?,
        deadline: call.timeout,
        body_limit: Some(EMBEDDING_BODY_LIMIT),
    };
    Ok(PreparedRequest::Embedding(Box::new(PreparedChat {
        http,
        retry: TransformRetry::DISABLED,
        client_model: operation.request.model.clone(),
    })))
}

pub(crate) struct SharedPlan {
    plan: EmbeddingPlan,
    extra_headers: Option<Json>,
}

impl fmt::Debug for SharedPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedPlan")
            .field("plan", &self.plan)
            .finish_non_exhaustive()
    }
}

pub(crate) fn shared_plan(
    mut call: EmbeddingCall,
    state: &mut LoggingState,
    env: &PrePostEnv<'_>,
) -> Result<SharedPlan, EmbeddingError> {
    let extra_headers = call.options.shift_remove("extra_headers");
    let plan = plan_embedding(call, state, env)?;
    Ok(SharedPlan {
        plan,
        extra_headers,
    })
}

// The plan's data is logged before and after the POST. Only the wire serializer sees the caller's header values.
#[derive(Serialize)]
struct WireBody<'a> {
    #[serde(flatten)]
    data: &'a IndexMap<String, Json>,
    extra_headers: &'a Json,
}

impl SharedPlan {
    pub(crate) async fn send(
        self,
        client: &ProxiedClient,
        state: &mut LoggingState,
        env: &PrePostEnv<'_>,
    ) -> Result<EmbeddingResponse, EmbeddingError> {
        let sent = match &self.extra_headers {
            Some(extra) => post_with_headers(client, &self.plan, extra).await,
            None => send_embedding(client, &self.plan).await,
        };
        finish_embedding(&self.plan, sent, state, env)
    }
}

async fn post_with_headers(
    client: &ProxiedClient,
    plan: &EmbeddingPlan,
    extra_headers: &Json,
) -> Result<Json, EmbeddingError> {
    let payload = WireBody {
        data: &plan.data,
        extra_headers,
    };
    let encoded = serde_json::to_vec(&payload).map_err(EmbeddingError::Encode)?;
    let post = OutboundRequest {
        method: Method::POST,
        url: Url::parse(&plan.url).map_err(EmbeddingError::Url)?,
        headers: header_map(&plan.headers).map_err(EmbeddingError::Header)?,
        query: Vec::new(),
        deadline: plan.timeout,
        body: RequestBody::Json(encoded),
    };
    let failure = |source| {
        if matches!(
            source,
            TransportError::Deadline(_) | TransportError::ConnectTimeout(_)
        ) {
            EmbeddingError::Timeout(source)
        } else {
            EmbeddingError::Transport(source)
        }
    };
    let stream = client.send_following(post).await.map_err(failure)?;
    let reply = stream
        .buffered(client.limits.body_bytes)
        .await
        .map_err(failure)?;
    let status = reply.status;
    if (200..300).contains(&status) {
        return serde_json::from_slice(&reply.body).map_err(EmbeddingError::Reply);
    }
    let text = String::from_utf8(reply.body)
        .map_err(|source| EmbeddingError::StatusBody { status, source })?;
    Err(EmbeddingError::Status { status, text })
}

pub async fn send_shared(
    call: EmbeddingCall,
    client: &ProxiedClient,
    state: &mut LoggingState,
    env: &PrePostEnv<'_>,
) -> Result<EmbeddingResponse, EmbeddingError> {
    let ready = shared_plan(call, state, env)?;
    ready.send(client, state, env).await
}

pub struct CometapiEmbedding<'source> {
    pub model: &'source str,
    pub input: &'source PromptJson,
    pub optional_params: &'source Object,
    pub api_base: Option<&'source str>,
    pub api_key: Option<&'source SecretString>,
    pub timeout: Duration,
}

impl CometapiEmbedding<'_> {
    // the branch passes an empty litellm_params map, so only the base and key the credential stage left reach the request
    pub fn prepared(&self) -> Result<PreparedRequest, CompatibleEmbeddingError> {
        let api_base = self.api_base.unwrap_or(DEFAULT_COMETAPI_API_BASE);
        let url =
            Url::parse(&complete_url(Some(api_base))).map_err(CompatibleEmbeddingError::Url)?;
        let headers = validate_environment(&Headers::new(), self.api_key);
        let body = transform_embedding_request(self.model, self.input, self.optional_params);
        let encoded = serde_json::to_vec(&body).map_err(CompatibleEmbeddingError::Encode)?;
        Ok(PreparedRequest::Embedding(Box::new(PreparedChat {
            http: PreparedHttp {
                method: Method::POST,
                url,
                headers: header_map(&headers).map_err(CompatibleEmbeddingError::Header)?,
                body: encoded,
                deadline: self.timeout,
                body_limit: None,
            },
            retry: TransformRetry::DISABLED,
            client_model: Some(self.model.to_owned()),
        })))
    }

    pub async fn execute(
        &self,
        client: &ProxiedClient,
    ) -> Result<EmbeddingResponse, CompatibleEmbeddingError> {
        let upstream = self.prepared()?.send(client).await?;
        let Upstream::Buffered(response) = upstream else {
            return Err(CompatibleEmbeddingError::Streamed);
        };
        let mut decoded: EmbeddingResponse = parse(response, "embedding")?;
        self.model.clone_into(&mut decoded.model);
        Ok(decoded)
    }
}
