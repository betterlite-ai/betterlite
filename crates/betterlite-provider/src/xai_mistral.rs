pub mod audio;
mod body;
mod failure;
mod prepare;
mod search;
mod target;
mod tests;

use crate::aiohttp_openai_dispatch::AiohttpChatResponse;
use crate::openai_dispatch::OpenAi;
use crate::operation::{
    ChatCompletion, ChatOperation, EmbeddingOperation, OperationError, OperationRequest,
    OperationResult, RequestKind, success,
};
use crate::prepared::body::{
    authorization_value, chat_request_fields, convert, parameter_policy, request_fields,
};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedRequest, Upstream};
use crate::provider::Adapter;
use crate::provider::subscription::failure as failed;
use crate::transform_retry::TransformRetry;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::params::ParameterError;
use betterlite_models::params::classification::EMBEDDING_STANDARD_NAMES;
use betterlite_openai::chat::response::{ChatResponse, ChatUsage};
use betterlite_openai::chat_choices::decode_chat_choices;
use betterlite_openai::mistral_chat::reply;
use betterlite_openai::mistral_embedding::MistralEmbeddingConfig;
use betterlite_openai::openai_base_config::{CatalogCapabilities, Object};
use betterlite_openai::xai_chat::response;
use betterlite_openai::xai_identity::decode_xai_models;
use betterlite_openai::xai_login::{
    listener::CallbackSettings,
    pkce::OsEntropy,
    service::{RandomUuids, XaiLogin},
};
use betterlite_openai::xai_tokens::XaiOauth;
use betterlite_openai::xai_usage::XaiUsage;
use betterlite_prompts::arguments::json::Object as Body;
use http::Method;
use serde_json::Number;
use std::str::FromStr as _;
use uuid::Uuid;

// the provider slugs whose calls this binding serves, read by the provider pick and its error body lookup
pub(crate) const XAI_MISTRAL_SLUGS: [&str; 3] = ["xai", "mistral", "codestral"];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct XaiMistral;

pub mod contract;
use contract::{NativeKind, native_error};
pub(crate) use contract::{XaiMistralPrepared, XaiMistralRequest, XaiMistralResult};

impl XaiMistral {
    pub fn auth<F, C, T, B, O>(
        oauth: XaiOauth<F, C, T>,
        browser: B,
        output: O,
    ) -> XaiLogin<F, C, T, OsEntropy, RandomUuids, B, O> {
        XaiLogin {
            oauth,
            entropy: OsEntropy,
            uuids: RandomUuids,
            browser,
            output,
            callbacks: CallbackSettings::default(),
        }
    }
}

fn unavailable() -> OperationError {
    OperationError::UnavailableAdapter {
        provider: XaiMistral::NAME.to_owned(),
    }
}

// Mistral accepts only encoding_format, then uses OpenAI's embedding transport.
fn prepare_embedding(
    input: &EmbeddingOperation,
    deployment: &Deployment,
    model: &str,
    catalog: &CatalogCapabilities,
) -> Result<PreparedRequest, OperationError> {
    let embedding = mapped_embedding(input, deployment, model)?;
    OpenAi.prepare(
        &OperationRequest::Embedding(Box::new(embedding)),
        deployment,
        catalog,
    )
}

fn mapped_embedding(
    input: &EmbeddingOperation,
    deployment: &Deployment,
    model: &str,
) -> Result<EmbeddingOperation, OperationError> {
    let fields = request_fields(&input.request, "embeddings")?;
    let (policy, _) = parameter_policy(&fields, deployment)?;
    let dropped = |name: &str| policy.additional_drop_params.iter().any(|key| key == name);
    let mut unsupported = Vec::new();
    for &name in EMBEDDING_STANDARD_NAMES {
        if !dropped(name)
            && !MistralEmbeddingConfig::SUPPORTED_PARAMS.contains(&name)
            && fields.contains_key(name)
        {
            unsupported.push(name.to_owned());
        }
    }
    if !unsupported.is_empty() && !policy.drop_params {
        return Err(OperationError::Parameters {
            source: ParameterError::Unsupported {
                model: model.to_owned(),
                names: unsupported,
            },
        });
    }
    let mut embedding = input.clone();
    model.clone_into(&mut embedding.model);
    let mut mapped = Object::new();
    MistralEmbeddingConfig::map_openai_params(&convert(&fields)?, &mut mapped);
    embedding.request.encoding_format = None;
    embedding.request.user = None;
    embedding.request.dimensions = None;
    embedding.request.passthrough.clear();
    // main.py's Mistral arm sends the mapped text as given, none included, so it rides in extra_body past OpenAI's none filter
    if dropped("encoding_format") {
        mapped.remove("encoding_format");
    }
    if let Some(JsonValue::Object(extra)) = fields.get("extra_body") {
        mapped.extend(convert::<_, Object>(extra)?);
    }
    if !mapped.is_empty() {
        let name = String::from("extra_body");
        embedding.request.passthrough.insert(name, convert(mapped)?);
    }
    Ok(embedding)
}

impl Adapter for XaiMistral {
    const NAME: &'static str = "xai_mistral";

    async fn credentials<'call>(
        &'call self,
        request: &'call OperationRequest,
        deployment: &'call mut Deployment,
    ) -> Result<(), OperationError> {
        target::fill_live(request, deployment).await
    }

    fn prepare(
        &self,
        request: &OperationRequest,
        deployment: &Deployment,
        catalog: &CatalogCapabilities,
    ) -> Result<PreparedRequest, OperationError> {
        let (slug, model) = deployment.model.split_once('/').ok_or_else(unavailable)?;
        if !XAI_MISTRAL_SLUGS.contains(&slug) {
            return Err(unavailable());
        }
        if let OperationRequest::XaiMistral(native) = request {
            return match native {
                XaiMistralRequest::Models if slug == "xai" => target::models(deployment),
                XaiMistralRequest::Models => Err(unavailable()),
                XaiMistralRequest::Native(action) if NativeKind::of(action).served_by(slug) => Ok(
                    PreparedRequest::XaiMistral(XaiMistralPrepared::Native(action.clone())),
                ),
                XaiMistralRequest::Native(action) => Err(native_error(action)),
            };
        }
        let resolved = target::resolve(deployment, slug)?;
        match request.kind() {
            RequestKind::Chat(chat) => prepare::prepare_chat(chat, &resolved, model, slug, false),
            RequestKind::Stream(chat) => prepare::prepare_chat(chat, &resolved, model, slug, true),
            RequestKind::Embedding(input) if slug == "mistral" => {
                prepare_embedding(input, &resolved, model, catalog)
            }
            RequestKind::Embedding(_) | RequestKind::Other => Err(unavailable()),
        }
    }

    async fn execute(
        &self,
        client: &ProxiedClient,
        prepared: &PreparedRequest,
        deployment: &Deployment,
    ) -> Result<Upstream, OperationError> {
        if let PreparedRequest::Embedding(_) = prepared {
            return OpenAi.execute(client, prepared, deployment).await;
        }
        let PreparedRequest::XaiMistral(prepared_plan) = prepared else {
            return Err(unavailable());
        };
        let plan = prepared_plan.http()?;
        let signed = target::sign(plan, deployment, client).await?;
        if let Some(model) = &plan.search {
            return search::execute(&signed, client, deployment, model).await;
        }
        let upstream = signed.send(client, plan.stream).await?;
        if let Upstream::Streaming(stream) = upstream {
            return Ok(search::events::native(stream, plan.xai));
        }
        Ok(upstream)
    }

    fn decode(
        &self,
        prepared: &PreparedRequest,
        upstream: Upstream,
    ) -> Result<OperationResult, OperationError> {
        if let PreparedRequest::Embedding(_) = prepared {
            return OpenAi.decode(prepared, upstream);
        }
        let PreparedRequest::XaiMistral(prepared_plan) = prepared else {
            return Err(unavailable());
        };
        let plan = prepared_plan.http()?;
        let answer = match upstream {
            Upstream::Streaming(stream) => return Ok(OperationResult::Stream(Box::new(stream))),
            Upstream::Buffered(raw) => success(raw)?,
            Upstream::Anthropic(_) => return Err(unavailable()),
        };
        if plan.chat.http.method == Method::GET {
            let names = decode_xai_models(answer.status, &answer.body)
                .map_err(|error| failed(error.to_string()))?;
            return Ok(OperationResult::XaiMistral(XaiMistralResult::Models(names)));
        }
        let model = plan.chat.client_model.as_deref();
        let reply = if plan.xai {
            let answered =
                response::transform_response(&response::ReplyInput { body: &answer.body })
                    .map_err(|error| failed(error.to_string()))?;
            let mut result = answered.response.for_client(model);
            carry_xai_usage(&mut result.usage, &answered.usage)?;
            reasoned(result, &answer.body)?
        } else {
            let decoded = reply::decode_mistral_chat(&answer.body)
                .map_err(|error| failed(error.to_string()))?;
            let body = serde_json::to_vec(&decoded.value)
                .map_err(|source| OperationError::Encode { source })?;
            reasoned(
                convert::<_, ChatResponse>(decoded.value)?.for_client(model),
                &body,
            )?
        };
        client_completion(reply, plan.search.is_some()).map(OperationResult::Chat)
    }
}

// convert_to_model_response_object takes each choice's reasoning and content from _extract_reasoning_content
fn reasoned(mut reply: ChatResponse, body: &[u8]) -> Result<ChatResponse, OperationError> {
    let choices = decode_chat_choices(body, None, false, Uuid::nil)
        .map_err(|error| failed(error.to_string()))?;
    let mut reasoning = Vec::new();
    for (choice, decoded) in reply.choices.iter_mut().zip(choices) {
        choice.message.content = decoded.message.content;
        reasoning.push(decoded.message.reasoning_content);
    }
    Ok(reply.with_reasoning(reasoning))
}

fn client_completion(reply: ChatResponse, search: bool) -> Result<ChatCompletion, OperationError> {
    let mut client: AiohttpChatResponse = convert(&reply)?;
    client.service_tier = reply.service_tier;
    client.usage = reply.usage;
    for (choice, original) in client.choices.iter_mut().zip(reply.choices) {
        if original.message.provider_specific_fields.refusal.is_none() {
            choice
                .message
                .extra
                .shift_remove("provider_specific_fields");
        }
        if search && original.provider_specific_fields.is_empty() {
            choice.provider_specific_fields = None;
        }
    }
    Ok(ChatCompletion::AiohttpOpenAi(Box::new(client)))
}

// LiteLLM's Usage keeps the xAI cost fields and the tool details as extra keys on the client usage block
fn carry_xai_usage(usage: &mut ChatUsage, reconciled: &XaiUsage) -> Result<(), OperationError> {
    if let Some(cost) = reconciled.cost {
        let number = Number::from_str(&cost.normalize().to_string())
            .map_err(|source| OperationError::Encode { source })?;
        usage
            .passthrough
            .insert(String::from("cost"), convert(JsonValue::Number(number))?);
    }
    if let Some(ticks) = &reconciled.cost_in_usd_ticks {
        usage
            .passthrough
            .insert(String::from("cost_in_usd_ticks"), ticks.clone());
    }
    if let Some(details) = &reconciled.server_side_tool_usage_details {
        usage.passthrough.insert(
            String::from("server_side_tool_usage_details"),
            serde_json::to_value(details).map_err(|source| OperationError::Encode { source })?,
        );
    }
    Ok(())
}
