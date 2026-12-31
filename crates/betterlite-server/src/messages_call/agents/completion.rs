use std::{collections::BTreeMap, sync::Arc};

use async_trait::async_trait;
use betterlite_core::api::messages_chat_options::system::insert_system_message;
use betterlite_core::api::messages_chat_output::error::ChatOutputError;
use betterlite_core::api::messages_chat_output::response::response_message;
use betterlite_core::api::messages_fake_stream::{MessagesFakeStream, MessagesFakeStreamError};
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult as Answer;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_foundry::chat::sources::NoSources;
use betterlite_foundry::credentials::agent::{
    AgentSecrets, AgentTokenRequest, get_azure_ai_agent_entra_token,
};
use betterlite_foundry::credentials::error::CredentialsError;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_openai::compatible_wire::header_map;
use betterlite_openai::openai_base_config::Object;
use betterlite_prompts::arguments::json::{Json, Object as Options};
use betterlite_prompts::message_content::Message;
use betterlite_provider::a2a_chat::records::A2aReply;
use betterlite_provider::a2a_chat::{
    auth::EntraResolver,
    error::{A2aError, A2aFailure},
    registry::{A2aAgentLookup, RegisteredA2aAgent, RegistryInput, resolve_agent_config},
    reply::{ReplyInput, TokenCounter, transform_response},
    request::{get_complete_url, transform_request, validate_environment},
};
use betterlite_provider::ollama_chat::ids::RandomIds;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_tokenizer::count::error::CountError;
use http::{HeaderMap, Method};
use secrecy::SecretString;
use serde::Deserialize;
use tokio::{runtime::Handle, task::JoinError};

use url::Url;

use super::AgentRoute;

#[derive(Debug, thiserror::Error)]
pub(super) enum AgentError {
    #[error("agent credentials unavailable")]
    Join(#[from] JoinError),
    #[error("the agent configuration or reply is invalid")]
    Fields(#[from] ResponseRewriteError),
    #[error("invalid agent URL")]
    Base(#[from] url::ParseError),
    #[error("invalid agent headers")]
    Headers(#[from] http::Error),
    #[error(transparent)]
    Request(#[from] A2aFailure),
    #[error("invalid agent JSON")]
    Json(#[from] serde_json::Error),
    #[error("the A2A transport failed")]
    Transport(#[from] TransportError),
    #[error("the agent returned HTTP {0}")]
    Refused(u16),
    #[error("the A2A agent returned an invalid reply")]
    Reply(#[from] A2aError),
    #[error(transparent)]
    Output(#[from] ChatOutputError),
    #[error(transparent)]
    Stream(#[from] MessagesFakeStreamError),
}

#[derive(Deserialize)]
struct Request {
    model: String,
    messages: Vec<Json>,
    #[serde(default)]
    stream: bool,
}
struct Authorized {
    agent: RegisteredA2aAgent,
    secrets: Arc<SecretLookup>,
    environment: BTreeMap<String, String>,
}
impl A2aAgentLookup for Authorized {
    fn agent_by_name(&self, _name: &str) -> Option<RegisteredA2aAgent> {
        Some(self.agent.clone())
    }
}
impl EntraResolver for Authorized {
    fn token(&self, params: &Options) -> Result<SecretString, CredentialsError> {
        let request = AgentTokenRequest {
            params,
            environment: &self.environment,
            secrets: &self.secrets,
            sources: &NoSources,
        };
        get_azure_ai_agent_entra_token(&request, &AgentSecrets::resolve(&request)?)
    }
    fn auth_header(&self, params: &Options) -> Result<BTreeMap<String, String>, CredentialsError> {
        let mut headers = validate_environment(&BTreeMap::new(), Some(&self.token(params)?));
        headers.remove("Content-Type");
        Ok(headers)
    }
}
#[async_trait]
impl TokenCounter for AgentRoute {
    async fn count_messages(&self, model: &str, messages: &[Message]) -> Result<u64, CountError> {
        let counter = self.counter.as_ref().ok_or(CountError::MissingInput)?;
        let rows: Vec<_> = serde_json::to_vec(messages)
            .and_then(|bytes| serde_json::from_slice(&bytes))
            .map_err(|source| CountError::Json { source })?;
        let count = counter
            .count_tokens(model, None, Some(&rows), false)
            .await?;
        u64::try_from(count).map_err(|_| CountError::Overflow)
    }
    async fn count_response_tokens(&self, model: &str, text: &str) -> Result<u64, CountError> {
        let counter = self.counter.as_ref().ok_or(CountError::MissingInput)?;
        let count = counter.count_tokens(model, Some(text), None, true).await?;
        u64::try_from(count).map_err(|_| CountError::Overflow)
    }
}
pub(super) async fn complete(
    route: &AgentRoute,
    params: Option<&RegisteredA2aAgent>,
    data: Object,
) -> Result<Answer, AgentError> {
    let mut request: Request = transcode(&data)?;
    insert_system_message(&mut request.messages, &transcode(&data)?);
    let messages: Vec<Message> = transcode(&request.messages)?;
    let (url, headers) = environment(route, params, request.model.clone()).await?;
    let reply = send(route, &request.model, &messages, url, headers).await?;
    let answer = response_message(&transcode(&reply)?, None, None)?;
    let body = transcode(&answer)?;
    if request.stream {
        return Ok(Answer::Stream(Box::new(MessagesFakeStream::new(&body)?)));
    }
    Ok(Answer::Response(body))
}
async fn environment(
    route: &AgentRoute,
    params: Option<&RegisteredA2aAgent>,
    name: String,
) -> Result<(Url, HeaderMap), AgentError> {
    let secrets = &route.server.shared.live_secrets;
    let resolver = Authorized {
        agent: params.cloned().ok_or(A2aFailure::MissingApiBase)?,
        environment: secrets.environment.lock().await.clone(),
        secrets: Arc::clone(&secrets.lookup),
    };
    let settings = Handle::current()
        .spawn_blocking(move || {
            let input = RegistryInput {
                agent_name: &name,
                api_base: None,
                api_key: None,
                headers: None,
            };
            resolve_agent_config(&input, &mut Options::new(), Some(&resolver), &resolver)
        })
        .await??;
    let url = Url::parse(&get_complete_url(settings.api_base.as_deref())?)?;
    let saved = settings.headers.unwrap_or_default();
    let headers = validate_environment(&saved, settings.api_key.as_ref());
    Ok((url, header_map(&headers)?))
}
async fn send(
    route: &AgentRoute,
    model: &str,
    messages: &[Message],
    url: Url,
    headers: HeaderMap,
) -> Result<A2aReply, AgentError> {
    let body = transform_request(messages, &Options::new(), &RandomIds)?;
    let client = &route.server.shared.client;
    let upstream = client
        .send_buffered(OutboundRequest {
            method: Method::POST,
            url,
            query: Vec::new(),
            headers,
            body: RequestBody::Json(serde_json::to_vec(&body)?),
            deadline: client.limits.read_timeout,
        })
        .await?;
    if !(200..300).contains(&upstream.status) {
        return Err(AgentError::Refused(upstream.status));
    }
    let input = ReplyInput {
        status: upstream.status,
        headers: &BTreeMap::new(),
        body: &upstream.body,
        messages,
        model,
    };
    Ok(transform_response(&input, &RandomIds, route).await?)
}
