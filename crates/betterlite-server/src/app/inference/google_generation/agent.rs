pub(crate) mod chunks;
pub(crate) mod failure;

use std::collections::BTreeMap;
use std::future::Future;
use std::str;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::genai::chat_call::{
    CompletionCall, CompletionExecutor, CompletionOutput,
};
use betterlite_foundry::credentials::error::CredentialsError;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody, text_headers};
use betterlite_http::proxy::{ProxiedClient, StreamResponse};
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::compatible_wire::header_map;
use betterlite_openai::stream::chunk::Chunk;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_prompts::message_content::Message;
use betterlite_provider::a2a_chat::auth::EntraResolver;
use betterlite_provider::a2a_chat::error::get_error_class;
use betterlite_provider::a2a_chat::records::A2aReply;
use betterlite_provider::a2a_chat::registry::{RegistryInput, resolve_agent_config};
use betterlite_provider::a2a_chat::reply::{ReplyInput, TokenCounter, transform_response};
use betterlite_provider::a2a_chat::request::{
    get_complete_url, map_openai_params, transform_request, validate_environment,
};
use betterlite_provider::oci_common::Clock;
use betterlite_provider::ollama_chat::ids::IdSource;
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::request::{Message as CountedMessage, TextInput, TokenRequest};
use futures_util::StreamExt as _;
use futures_util::stream;
use http::Method;
use secrecy::SecretString;
use serde::Serialize;
use url::Url;

use self::chunks::{agent_chunks, chunk, delta};
use self::failure::A2aCallError;
use crate::app::agents::services::a2a_lookup::RegistryA2aLookup;

pub(crate) const A2A_PREFIX: &str = "a2a/";
const STREAM: &str = "stream";
const NO_ENTRA: &str = "The Google generation routes mint no Entra token for an A2A agent.";

// litellm.acompletion's a2a arm under the GenAI adapter: _complete_a2a's registry lookup, then the HTTP handler over A2AConfig
pub(crate) struct A2aCompletion {
    pub(crate) client: ProxiedClient,
    pub(crate) agents: RegistryA2aLookup,
    pub(crate) ids: Arc<dyn IdSource>,
    pub(crate) clock: Arc<dyn Clock>,
    // A2AConfig's usage estimate is best effort, so a counter token_counting's limits refuse leaves the reply without usage
    pub(crate) counter: Option<Arc<Counter>>,
}

// The proxy holds no Azure AD token source for this hop, so an Entra agent is refused by name instead of called without its token
pub(super) struct NoEntra;

impl EntraResolver for NoEntra {
    fn token(&self, _params: &Object) -> Result<SecretString, CredentialsError> {
        Err(CredentialsError::AgentTokenUnresolved { help: NO_ENTRA })
    }

    fn auth_header(&self, _params: &Object) -> Result<BTreeMap<String, String>, CredentialsError> {
        Err(CredentialsError::AgentTokenUnresolved { help: NO_ENTRA })
    }
}

impl A2aCompletion {
    // token_counter(model=..., messages=...) for the prompt, or (text=..., count_response_tokens=True) for the reply
    async fn count(
        &self,
        model: &str,
        text: Option<&TextInput>,
        messages: Option<&[CountedMessage]>,
    ) -> Result<u64, CountError> {
        let counter = self.counter.as_ref().ok_or(CountError::LimitsOverflow)?;
        let request = TokenRequest {
            model,
            custom_tokenizer: None,
            text,
            messages,
            count_response_tokens: Some(text.is_some()),
            tools: None,
            tool_choice: None,
        };
        let tokens = counter.count(&request).await?;
        u64::try_from(tokens).ok().ok_or(CountError::Overflow)
    }

    // A2AConfig.transform_request posted to the agent's URL, and whether the mapped params ask the agent for a stream
    async fn send(
        &self,
        call: &CompletionCall,
        name: &str,
        messages: &[Message],
    ) -> Result<(StreamResponse, bool), A2aCallError> {
        let mut requested = Object::new();
        requested.insert(STREAM.to_owned(), Json::Bool(call.request.stream));
        let mut optional = Object::new();
        map_openai_params(&requested, &mut optional);
        let params = call.litellm_params.as_ref();
        let extra: Option<BTreeMap<String, String>> =
            call.forwarded.extra_headers.as_ref().map(|headers| {
                headers
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect()
            });
        let input = RegistryInput {
            agent_name: name,
            api_base: params.and_then(|given| given.api_base.as_deref()),
            api_key: params.and_then(|given| given.api_key.as_ref()),
            headers: extra.as_ref(),
        };
        let resolved = resolve_agent_config(&input, &mut optional, Some(&self.agents), &NoEntra)?;
        let headers = resolved.headers.unwrap_or_default();
        let body = transform_request(messages, &optional, self.ids.as_ref())?;
        let request = OutboundRequest {
            method: Method::POST,
            url: Url::parse(&get_complete_url(resolved.api_base.as_deref())?)?,
            query: Vec::new(),
            headers: header_map(&validate_environment(&headers, resolved.api_key.as_ref()))?,
            body: RequestBody::Json(serde_json::to_vec(&body)?),
            deadline: self.client.limits.read_timeout,
        };
        let sent = self.client.send_following(request).await?;
        Ok((sent, optional.get(STREAM) == Some(&Json::Bool(true))))
    }

    // A2AConfig.transform_response over the whole reply, or the agent's error class for a status outside 2xx
    async fn reply(
        &self,
        sent: StreamResponse,
        name: &str,
        messages: &[Message],
        created: u64,
    ) -> Result<ChatResponse, A2aCallError> {
        let answer = sent.buffered(self.client.limits.body_bytes).await?;
        let answer_headers: BTreeMap<String, String> = text_headers(&answer.headers);
        if !(200..300).contains(&answer.status) {
            let text = str::from_utf8(&answer.body).unwrap_or_default();
            let error = get_error_class(text, answer.status, answer_headers);
            return Err(A2aCallError::Reply(error));
        }
        let reply_input = ReplyInput {
            model: name,
            status: answer.status,
            headers: &answer_headers,
            body: &answer.body,
            messages,
        };
        let reply = transform_response(&reply_input, self.ids.as_ref(), self).await?;
        let completed = Completed {
            reply: &reply,
            object: "chat.completion",
            created,
        };
        Ok(serde_json::from_slice(&serde_json::to_vec(&completed)?)?)
    }
}

#[async_trait]
impl TokenCounter for A2aCompletion {
    async fn count_messages(&self, model: &str, messages: &[Message]) -> Result<u64, CountError> {
        let encoded = serde_json::to_vec(messages).map_err(|source| CountError::Json { source })?;
        let counted: Vec<CountedMessage> =
            serde_json::from_slice(&encoded).map_err(|source| CountError::Json { source })?;
        self.count(model, None, Some(&counted)).await
    }

    async fn count_response_tokens(&self, model: &str, text: &str) -> Result<u64, CountError> {
        let input = TextInput::One(text.to_owned());
        self.count(model, Some(&input), None).await
    }
}

// ModelResponse's own object and created next to the fields A2AConfig.transform_response fills
#[derive(Serialize)]
struct Completed<'reply> {
    #[serde(flatten)]
    reply: &'reply A2aReply,
    object: &'static str,
    created: u64,
}

// fake_stream: an agent whose card turns streaming off answers the whole reply as one chunk
fn one_chunk(response: ChatResponse) -> CompletionOutput {
    let usage = Some(response.usage.clone());
    let first = response.choices.into_iter().next();
    let content = first
        .as_ref()
        .and_then(|choice| choice.message.content.clone());
    let role = Some("assistant".to_owned());
    let finish = first.and_then(|choice| choice.finish_reason);
    let piece = Chunk {
        usage,
        ..chunk(
            response.id,
            response.created,
            response.model,
            delta(role, content),
            finish,
        )
    };
    CompletionOutput::Stream(stream::iter([piece]).boxed())
}

impl CompletionExecutor for A2aCompletion {
    type Error = A2aCallError;

    fn completion(&self, _call: CompletionCall) -> Result<CompletionOutput, A2aCallError> {
        Err(A2aCallError::Blocking)
    }

    fn acompletion(
        &self,
        call: CompletionCall,
    ) -> impl Future<Output = Result<CompletionOutput, A2aCallError>> + Send {
        async move {
            let model = call.request.model.clone().unwrap_or_default();
            let name = model.strip_prefix(A2A_PREFIX).unwrap_or(&model);
            let messages: Vec<Message> =
                serde_json::from_slice(&serde_json::to_vec(&call.request.messages)?)?;
            let (sent, streaming) = self.send(&call, name, &messages).await?;
            let created = u64::try_from(self.clock.now().timestamp()).unwrap_or(0);
            if streaming && sent.response.status().is_success() {
                let id = self.ids.next_id();
                let chunks = agent_chunks(sent.body_stream(), id, name.to_owned(), created);
                return Ok(CompletionOutput::Stream(chunks));
            }
            let response = self.reply(sent, name, &messages, created).await?;
            if call.request.stream {
                return Ok(one_chunk(response));
            }
            Ok(CompletionOutput::Response(Box::new(response)))
        }
    }
}
