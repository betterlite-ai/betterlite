use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use betterlite_a2a::agentcore_transform::SignedRequest;
use betterlite_a2a::agentcore_transform::runtime::{
    AgentCoreRuntime, HttpRequest, HttpResponse, SigningRequest, StreamedResponse,
};
use betterlite_bedrock::agentcore_request::identifiers::{runtime_session_id, runtime_user_id};
use betterlite_bedrock::agentcore_request::signing::{SignRequest, sign_request};
use betterlite_bedrock::agentcore_request::url::complete_url;
use betterlite_bedrock::credentials::CredentialSource as _;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_bedrock::model_routes::ParamMap;
use betterlite_bedrock::signing::target::RegionInputs;
use betterlite_config::sections::bedrock_aws_endpoints;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_core::agents::json::AgentJson;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_openai::aleph_alpha::lines::decode_lines;
use futures_util::stream::BoxStream;
use futures_util::{FutureExt as _, StreamExt as _};
use http::Method;
use secrecy::SecretString;
use uuid::Uuid;

use super::error::A2aPortError;
use super::transports::{outbound, response_content_type};

type Params = BTreeMap<String, AgentJson>;

// LiteLLM's AmazonAgentCoreConfig, its AWS signer and the A2A httpx client, over the one pooled client and the server's AWS chain
#[derive(Clone)]
pub struct A2aAgentCore {
    pub client: ProxiedClient,
    pub credentials: AwsCredentialChain,
    // AWS_BEARER_TOKEN_BEDROCK, the token LiteLLM's _sign_request falls back to when the agent sets no api_key
    pub configured_bearer: Option<SecretString>,
    pub regions: bedrock_aws_endpoints::Settings,
    // get_async_httpx_client's cached-client timeout: litellm_settings.request_timeout, else 600 s
    pub timeout: Duration,
    pub now: fn() -> SystemTime,
}

fn param_map(params: &Params) -> Result<ParamMap, A2aPortError> {
    serde_json::to_value(params)
        .and_then(serde_json::from_value)
        .map_err(A2aPortError::Params)
}

// the Bedrock signer takes optional header values, and every header the A2A transform sets has one
fn header_pairs(headers: &BTreeMap<String, String>) -> Vec<(String, Option<String>)> {
    headers
        .iter()
        .map(|(name, value)| (name.clone(), Some(value.clone())))
        .collect()
}

impl A2aAgentCore {
    // the signed body is already JSON and its headers carry the Content-Type the signature covers
    fn signed_post(&self, request: &HttpRequest<'_>) -> Result<OutboundRequest, A2aPortError> {
        outbound(
            Method::POST,
            request.url,
            request.headers,
            RequestBody::Json(request.body.to_vec()),
            self.timeout,
        )
    }
}

impl AgentCoreRuntime for A2aAgentCore {
    type Error = A2aPortError;
    type Lines = BoxStream<'static, Result<String, A2aPortError>>;

    fn complete_url(&self, model: &str, optional_params: &Params) -> Result<String, A2aPortError> {
        complete_url(model, &param_map(optional_params)?)
            .map_err(|error| A2aPortError::AgentCore(Box::new(error)))
    }

    fn session_id(
        &self,
        optional_params: &Params,
        generated: Uuid,
    ) -> Result<String, A2aPortError> {
        runtime_session_id(&param_map(optional_params)?, generated)
            .map_err(|error| A2aPortError::AgentCore(Box::new(error)))
    }

    fn user_id(&self, optional_params: &Params) -> Result<Option<String>, A2aPortError> {
        runtime_user_id(&param_map(optional_params)?)
            .map_err(|error| A2aPortError::AgentCore(Box::new(error)))
    }

    async fn sign(&self, request: &SigningRequest<'_>) -> Result<SignedRequest, A2aPortError> {
        let supplied = header_pairs(request.headers);
        let optional_params = param_map(request.optional_params)?;
        let signing = SignRequest {
            headers: &supplied,
            optional_params: &optional_params,
            request_data: request.request_data,
            api_base: request.api_base,
            model: Some(request.model),
            api_key: request.api_key,
            configured_bearer: self.configured_bearer.as_ref(),
            region_inputs: RegionInputs {
                environment_region_name: self.regions.aws_region_name.as_deref(),
                environment_region: self.regions.aws_region.as_deref(),
                session_region: self.regions.session_region.as_deref(),
            },
            now: (self.now)(),
        };
        let signed = Box::pin(sign_request(
            signing,
            |settings: &AwsSettings, region: &str| {
                self.credentials
                    .resolve(settings.clone(), region.to_owned())
                    .boxed()
            },
        ))
        .await
        .map_err(|error| A2aPortError::AgentCore(Box::new(error)))?;
        Ok(SignedRequest {
            url: signed.url,
            headers: signed.headers.into_iter().collect(),
            body: signed.body,
        })
    }

    async fn post(&self, request: &HttpRequest<'_>) -> Result<HttpResponse, A2aPortError> {
        let answer = self
            .client
            .send_following(self.signed_post(request)?)
            .await?
            .buffered(self.client.limits.body_bytes)
            .await?;
        Ok(HttpResponse {
            status: answer.status,
            body: answer.body,
        })
    }

    async fn post_stream(
        &self,
        request: &HttpRequest<'_>,
    ) -> Result<StreamedResponse<Self::Lines>, A2aPortError> {
        let response = self
            .client
            .send_following(self.signed_post(request)?)
            .await?;
        let status = response.response.status().as_u16();
        let content_type = response_content_type(&response);
        // httpx's aiter_lines over the body, each line bounded like a buffered answer
        let lines = decode_lines(response, self.client.limits.body_bytes)
            .map(|line| line.map_err(|error| A2aPortError::Lines(Box::new(error))))
            .boxed();
        Ok(StreamedResponse {
            status,
            content_type,
            lines,
        })
    }
}
