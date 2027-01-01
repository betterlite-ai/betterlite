use super::{
    AgentBridge, AgentRoute, Arc, JsonMap, RegisteredA2aAgent, RequestMap, ResponseRewriteError,
    ServerState, transcode,
};
use crate::api::ocr_wiring::azure::Sources;
use crate::app::inference::sdk_hooks::continuation::streamed;
use crate::messages_call::outcome::MessagesOutcome;
use crate::redis_cloud_auth::azure_http::AzureHttp;
use async_trait::async_trait;
use betterlite_azure::azure_client_secret::{SecretSnapshot, transport::Transport};
use betterlite_azure::azure_username_password::transport::Transport as PasswordTransport;
use betterlite_azure::oidc_exchange::transport::Transport as ExchangeTransport;
use betterlite_core::api::messages_chat_content::{
    ChatTarget, error::ChatContentError, translate_messages,
};
use betterlite_core::api::messages_chat_options::system::insert_system_message;
use betterlite_core::api::messages_chat_output::error::ChatOutputError;
use betterlite_core::api::messages_chat_output::response::response_message;
use betterlite_core::api::messages_fake_stream::{MessagesFakeStream, MessagesFakeStreamError};
use betterlite_core::shadow_requests::surfaces::environment::NoCapabilities;
use betterlite_foundry::credentials::agent::{
    AgentSecrets, AgentTokenRequest, get_azure_ai_agent_entra_token,
};
use betterlite_foundry::credentials::error::CredentialsError;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_openai::compatible_wire::header_map;
use betterlite_prompts::arguments::json::{Json, Object as Options};
use betterlite_prompts::message_content::Message;
use betterlite_provider::a2a_chat::records::A2aReply;
use betterlite_provider::a2a_chat::{
    auth::{EntraResolver, a2a_hop_uses_entra},
    error::{A2aError, A2aFailure},
    registry::{A2aAgentLookup, RegistryInput, resolve_agent_config},
    reply::{ReplyInput, TokenCounter, transform_response},
    request::{get_complete_url, transform_request, validate_environment},
};
use betterlite_provider::ollama_chat::ids::RandomIds;
use betterlite_tokenizer::count::error::CountError;
use http::{HeaderMap, Method};
use secrecy::SecretString;
use serde::Deserialize;
use std::collections::BTreeMap;
use tokio::{runtime::Handle, task::JoinError};
use url::Url;
mod azure;
mod tests;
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
    Input(#[from] ChatContentError),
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
trait GrantHttp: Transport + PasswordTransport + ExchangeTransport {}
impl<Client> GrantHttp for Client where Client: Transport + PasswordTransport + ExchangeTransport {}
struct Authorized {
    agent: RegisteredA2aAgent,
    live: Sources,
    resolved: AgentSecrets,
    http: Arc<dyn GrantHttp>,
}
impl Authorized {
    async fn prepare(
        agent: RegisteredA2aAgent,
        server: Arc<ServerState>,
        http: Arc<dyn GrantHttp>,
    ) -> Result<Self, A2aFailure> {
        let environment = server.shared.live_secrets.environment.lock().await.clone();
        let mut live = Sources {
            server,
            environment,
            values: SecretSnapshot::default(),
        };
        let params = &agent.litellm_params;
        let provider = params.get("custom_llm_provider").and_then(Json::as_str);
        let mut resolved = AgentSecrets::default();
        if a2a_hop_uses_entra(params, provider) {
            let lookup = &live.server.shared.live_secrets.lookup;
            resolved = AgentSecrets::resolve(params, &live.environment, lookup).await?;
            let assertion = params
                .get("azure_ad_token")
                .and_then(Json::as_str)
                .map(SecretString::from);
            live.values = SecretSnapshot::prepare(&live, None, assertion.as_ref()).await;
        }
        Ok(Self {
            agent,
            live,
            resolved,
            http,
        })
    }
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
            environment: &self.live.environment,
            secrets: &self.live.server.shared.live_secrets.lookup,
            sources: self,
        };
        get_azure_ai_agent_entra_token(&request, &self.resolved)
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
        u64::try_from(count).map_err(|_error| CountError::Overflow)
    }
    async fn count_response_tokens(&self, model: &str, text: &str) -> Result<u64, CountError> {
        let counter = self.counter.as_ref().ok_or(CountError::MissingInput)?;
        let count = counter.count_tokens(model, Some(text), None, true).await?;
        u64::try_from(count).map_err(|_error| CountError::Overflow)
    }
}
pub(super) async fn complete(
    bridge: &AgentBridge<'_>,
    data: &RequestMap,
) -> Result<MessagesOutcome, AgentError> {
    let request: Request = transcode(data)?;
    let target = ChatTarget {
        model: Some(&request.model),
        custom_llm_provider: Some("a2a"),
    };
    let mut translated =
        translate_messages(&request.messages, &target, false, &mut NoCapabilities).await?;
    insert_system_message(&mut translated, &transcode(data)?);
    let messages: Vec<Message> = transcode(&translated)?;
    let (url, headers) = environment(bridge, request.model.clone()).await?;
    let reply = send(bridge.route, &request.model, &messages, url, headers).await?;
    let answer = response_message(&transcode(&reply)?, None, None)?;
    if request.stream {
        return Ok(streamed(MessagesFakeStream::new(&transcode(&answer)?)?));
    }
    let body = transcode(&answer)?;
    let hidden = JsonMap::new();
    Ok(MessagesOutcome::Message { body, hidden })
}
async fn environment(
    bridge: &AgentBridge<'_>,
    name: String,
) -> Result<(Url, HeaderMap), AgentError> {
    let server = &bridge.route.server;
    let entry = bridge.params.get().ok_or(A2aFailure::MissingApiBase)?;
    let http = Arc::new(AzureHttp {
        runtime: Handle::current(),
        client: server.shared.client.clone(),
    });
    let resolver = Authorized::prepare(entry.clone(), Arc::clone(server), http).await?;
    let resolve = move || {
        let input = RegistryInput {
            agent_name: &name,
            api_base: None,
            api_key: None,
            headers: None,
        };
        resolve_agent_config(&input, &mut Options::new(), Some(&resolver), &resolver)
    };
    let settings = Handle::current().spawn_blocking(resolve).await??;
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
    let request = OutboundRequest {
        method: Method::POST,
        url,
        query: Vec::new(),
        headers,
        body: RequestBody::Json(serde_json::to_vec(&body)?),
        deadline: client.limits.read_timeout,
    };
    let upstream = client.send_buffered(request).await?;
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
