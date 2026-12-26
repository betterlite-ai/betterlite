use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_a2a::pydantic_ai_submit::{AgentRequest, AgentResponse, AgentTransport};
use betterlite_a2a::watsonx_credentials::bearer::{
    TokenHttpResponse, TokenRequest, TokenTransport,
};
use betterlite_a2a::watsonx_run::transport::{
    RunFailure, RunRequest, RunResponse, RunTransport, StreamBody, StreamResponse,
};
use betterlite_core::agents::json::AgentJson;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::StreamResponse as Upstream;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::stream::BodyStream;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_openai::compatible_wire::header_map;
use futures_util::StreamExt as _;
use http::Method;
use http::header::{CONTENT_TYPE, HeaderValue};
use secrecy::{ExposeSecret as _, SecretSlice};
use tokio::time::sleep;
use url::Url;

use super::error::A2aPortError;

// LiteLLM's watsonx run handlers lend their 90 s client to the token call, and a TokenRequest carries no deadline
const TOKEN_TIMEOUT: Duration = Duration::from_secs(90);

// LiteLLM's httpx calls for Pydantic AI, watsonx Orchestrate and its tokens, over the one pooled client
#[derive(Clone)]
pub struct A2aHttp {
    pub client: ProxiedClient,
}

pub(super) fn outbound(
    method: Method,
    url: &str,
    headers: &BTreeMap<String, String>,
    body: RequestBody,
    deadline: Duration,
) -> Result<OutboundRequest, A2aPortError> {
    Ok(OutboundRequest {
        method,
        url: Url::parse(url).map_err(|source| A2aPortError::Url {
            url: url.to_owned(),
            source,
        })?,
        query: Vec::new(),
        headers: header_map(headers).map_err(A2aPortError::Headers)?,
        body,
        deadline,
    })
}

fn run_outbound(method: Method, request: &RunRequest<'_>) -> Result<OutboundRequest, A2aPortError> {
    let body = match request.body {
        Some(run) => RequestBody::Json(serde_json::to_vec(run).map_err(A2aPortError::Encode)?),
        None => RequestBody::Empty,
    };
    outbound(
        method,
        request.url,
        request.headers,
        body,
        request.limits.timeout,
    )
}

// httpx raises its own timeout for a connect or read that ran out, and LiteLLM turns it into litellm.Timeout
fn run_failure(error: TransportError) -> RunFailure<A2aPortError> {
    if matches!(
        error,
        TransportError::ConnectTimeout(_) | TransportError::Deadline(_)
    ) {
        RunFailure::Timeout
    } else {
        RunFailure::Transport(A2aPortError::Transport(error))
    }
}

// httpx's response.headers.get("content-type", ""): an absent or non-text header reads as empty
pub(super) fn response_content_type(response: &Upstream) -> String {
    response
        .response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

async fn read_chunks(mut body: BodyStream, max: usize) -> StreamBody<A2aPortError> {
    let mut chunks = Vec::new();
    let mut total = 0_usize;
    while let Some(next) = body.next().await {
        let chunk = match next {
            Ok(chunk) => chunk,
            Err(error) => return StreamBody::ReadFailed(A2aPortError::Read(error)),
        };
        total = total.saturating_add(chunk.len());
        if total > max {
            return StreamBody::TooLarge { max };
        }
        chunks.push(chunk);
    }
    StreamBody::Chunks(chunks)
}

impl A2aHttp {
    async fn buffered_run(
        &self,
        method: Method,
        request: &RunRequest<'_>,
    ) -> Result<RunResponse, RunFailure<A2aPortError>> {
        let prepared = run_outbound(method, request).map_err(RunFailure::Transport)?;
        let answer = self
            .client
            .send_following(prepared)
            .await
            .map_err(run_failure)?
            .buffered(request.limits.max_response_bytes)
            .await
            .map_err(run_failure)?;
        Ok(RunResponse {
            status: answer.status,
            body: answer.body,
        })
    }
}

impl AgentTransport for A2aHttp {
    type Error = A2aPortError;

    async fn post(&self, request: &AgentRequest<'_>) -> Result<AgentResponse, A2aPortError> {
        let encoded = serde_json::to_vec(request.body).map_err(A2aPortError::Encode)?;
        let prepared = outbound(
            Method::POST,
            request.url,
            request.headers,
            RequestBody::Json(encoded),
            request.timeout,
        )?;
        let answer = self
            .client
            .send_following(prepared)
            .await?
            .buffered(self.client.limits.body_bytes)
            .await?;
        // httpx raises on the status before LiteLLM reads the body, so a refused answer's body is never parsed
        if !(200..300).contains(&answer.status) {
            return Ok(AgentResponse {
                status: answer.status,
                body: AgentJson::Null,
            });
        }
        let parsed = serde_json::from_slice(&answer.body).map_err(A2aPortError::NotJson)?;
        Ok(AgentResponse {
            status: answer.status,
            body: parsed,
        })
    }

    async fn pause(&self, duration: Duration) {
        sleep(duration).await;
    }
}

impl RunTransport for A2aHttp {
    type Error = A2aPortError;

    async fn post(
        &self,
        request: &RunRequest<'_>,
    ) -> Result<RunResponse, RunFailure<A2aPortError>> {
        self.buffered_run(Method::POST, request).await
    }

    async fn get(&self, request: &RunRequest<'_>) -> Result<RunResponse, RunFailure<A2aPortError>> {
        self.buffered_run(Method::GET, request).await
    }

    async fn post_stream(
        &self,
        request: &RunRequest<'_>,
    ) -> Result<StreamResponse<A2aPortError>, RunFailure<A2aPortError>> {
        let prepared = run_outbound(Method::POST, request).map_err(RunFailure::Transport)?;
        let response = self
            .client
            .send_following(prepared)
            .await
            .map_err(run_failure)?;
        let status = response.response.status().as_u16();
        let content_type = response_content_type(&response);
        let body = read_chunks(response.body_stream(), request.limits.max_response_bytes).await;
        Ok(StreamResponse {
            status,
            content_type,
            body,
        })
    }

    async fn pause(&self, duration: Duration) {
        sleep(duration).await;
    }
}

impl TokenTransport for A2aHttp {
    type Error = A2aPortError;

    async fn post(&self, request: &TokenRequest) -> Result<TokenHttpResponse, A2aPortError> {
        let content_type = HeaderValue::try_from(request.content_type).map_err(|source| {
            A2aPortError::ContentType {
                content_type: request.content_type,
                source,
            }
        })?;
        let body = RequestBody::Bytes {
            content_type,
            data: request.body.expose_secret().to_vec(),
        };
        let prepared = outbound(
            Method::POST,
            &request.url,
            &BTreeMap::new(),
            body,
            TOKEN_TIMEOUT,
        )?;
        let answer = self
            .client
            .send_following(prepared)
            .await?
            .buffered(self.client.limits.body_bytes)
            .await?;
        Ok(TokenHttpResponse {
            status: answer.status,
            body: SecretSlice::from(answer.body),
        })
    }
}
