pub mod audio;
mod search;
mod target;
mod tests;

use crate::openai_dispatch::OpenAi;
use crate::operation::{
    ChatCompletion, ChatOperation, OperationError, OperationRequest, OperationResult, RequestKind,
    success,
};
use crate::prepared::body::{authorization_value, chat_request_fields, convert};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedRequest, Upstream};
use crate::provider::Adapter;
use crate::transform_retry::TransformRetry;
use betterlite_core::xai_mistral::Efforts;
use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::chat_content::{ChatContent, RefuseDownloads};
use betterlite_openai::mistral_chat::{reply, request};
use betterlite_openai::mistral_embedding::MistralEmbeddingConfig;
use betterlite_openai::mistral_options;
use betterlite_openai::openai_base_config::{CatalogCapabilities, Object};
use betterlite_openai::xai_chat::{params, request as grok, response};
use betterlite_openai::xai_login::{
    listener::CallbackSettings,
    pkce::OsEntropy,
    service::{RandomUuids, XaiLogin},
};
use betterlite_openai::xai_tokens::XaiOauth;
use betterlite_prompts::arguments::json::{Json, Object as Body};
use http::{HeaderMap, Method, header::AUTHORIZATION};
use secrecy::ExposeSecret as _;
use std::collections::BTreeMap;
use std::fmt::Display;
use std::io;
use url::Url;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct XaiMistral;
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct XaiMistralRequest;
pub struct XaiMistralResult;
#[derive(Debug, Clone)]
pub struct XaiMistralPrepared {
    chat: Box<PreparedChat>,
    xai: bool,
    stream: bool,
    search: Option<String>,
}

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
fn failed(error: impl Display) -> OperationError {
    let source = serde_json::Error::io(io::Error::other(error.to_string()));
    OperationError::Encode { source }
}

impl Adapter for XaiMistral {
    const NAME: &'static str = "xai_mistral";
    fn prepare(
        &self,
        request: &OperationRequest,
        deployment: &Deployment,
        catalog: &CatalogCapabilities,
    ) -> Result<PreparedRequest, OperationError> {
        let (slug, model) = deployment.model.split_once('/').ok_or_else(unavailable)?;
        if !matches!(slug, "mistral" | "codestral" | "xai") {
            return Err(unavailable());
        }
        let resolved = target::resolve(deployment, slug)?;
        match request.kind() {
            RequestKind::Chat(chat) => prepare_chat(chat, &resolved, model, slug, false),
            RequestKind::Stream(chat) => prepare_chat(chat, &resolved, model, slug, true),
            RequestKind::Embedding(input) if slug == "mistral" => {
                let mut embedding = input.clone();
                model.clone_into(&mut embedding.model);
                let mut fields = Object::new();
                MistralEmbeddingConfig::map_openai_params(&convert(&input.request)?, &mut fields);
                embedding.request.encoding_format =
                    fields.remove("encoding_format").map(convert).transpose()?;
                embedding.request.user = None;
                embedding.request.dimensions = None;
                embedding.request.passthrough.clear();
                OpenAi.prepare(
                    &OperationRequest::Embedding(Box::new(embedding)),
                    &resolved,
                    catalog,
                )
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
        let PreparedRequest::XaiMistral(plan) = prepared else {
            return Err(unavailable());
        };
        if let Some(model) = &plan.search {
            return search::execute(&plan.chat, client, deployment, model).await;
        }
        plan.chat.send(client, plan.stream).await
    }

    fn decode(
        &self,
        prepared: &PreparedRequest,
        upstream: Upstream,
    ) -> Result<OperationResult, OperationError> {
        if let PreparedRequest::Embedding(_) = prepared {
            return OpenAi.decode(prepared, upstream);
        }
        let PreparedRequest::XaiMistral(plan) = prepared else {
            return Err(unavailable());
        };
        let answer = match upstream {
            Upstream::Streaming(stream) => return Ok(OperationResult::Stream(Box::new(stream))),
            Upstream::Buffered(raw) => success(raw)?,
            Upstream::Anthropic(_) => return Err(unavailable()),
        };
        let reply = if plan.xai {
            response::transform_response(&response::ReplyInput { body: &answer.body })
                .map_err(failed)?
                .response
        } else {
            convert(
                reply::decode_mistral_chat(&answer.body)
                    .map_err(failed)?
                    .value,
            )?
        };
        let result = reply.for_client(plan.chat.client_model.as_deref());
        Ok(OperationResult::Chat(ChatCompletion::OpenAi(Box::new(
            result,
        ))))
    }
}

fn prepare_chat(
    chat: &ChatOperation,
    deployment: &Deployment,
    model: &str,
    slug: &str,
    stream: bool,
) -> Result<PreparedRequest, OperationError> {
    let key = deployment
        .credential()
        .ok_or(OperationError::MissingApiKey)?;
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, authorization_value(key.expose_secret())?);
    let xai = slug == "xai";
    let search = (xai
        && chat
            .request
            .passthrough
            .get("web_search_options")
            .is_some_and(|options| !options.is_null()))
    .then(|| model.replace("responses/", ""));
    let (url, body) = payload(chat, deployment, model, search.as_deref(), stream)?;
    let http = PreparedHttp {
        method: Method::POST,
        url,
        headers,
        body,
        deadline: deployment.timeout,
        body_limit: None,
    };
    let prepared = PreparedChat {
        http,
        retry: TransformRetry::DISABLED,
        client_model: chat.request.model.clone(),
    };
    Ok(PreparedRequest::XaiMistral(XaiMistralPrepared {
        chat: Box::new(prepared),
        xai,
        stream,
        search,
    }))
}
fn payload(
    chat: &ChatOperation,
    deployment: &Deployment,
    model: &str,
    search_model: Option<&str>,
    stream: bool,
) -> Result<(Url, Vec<u8>), OperationError> {
    let output = if let Some(name) = search_model {
        (
            deployment.endpoint_for("responses"),
            search::kwargs(chat, name, stream)?,
        )
    } else {
        let mut data = chat_body(chat, deployment, model)?;
        if stream {
            data.insert("stream".to_owned(), Json::Bool(true));
        }
        (
            deployment.endpoint.clone(),
            serde_json::to_vec(&data).map_err(failed)?,
        )
    };
    Ok(output)
}

fn chat_body(
    chat: &ChatOperation,
    deployment: &Deployment,
    model: &str,
) -> Result<Body, OperationError> {
    let fields = chat_request_fields(&chat.request)?.params;
    let messages = &chat.request.messages;
    if deployment.model.starts_with("xai/") {
        let supports = deployment
            .regional
            .as_deref()
            .is_some_and(|runtime| runtime.supports_reasoning(model, "xai"));
        let mut mapped = Body::new();
        params::map_openai_params(model, supports, &convert(fields)?, &mut mapped)
            .map_err(failed)?;
        return grok::transform_request(&ChatContent {
            model,
            messages,
            optional_params: &mapped,
            provider: Some("xai"),
            api_base: Some(&deployment.api_base),
            global_api_base: None,
            openai_system_messages_first: false,
            environment: &BTreeMap::new(),
            downloads: &RefuseDownloads,
        })
        .map_err(failed);
    }
    mistral_body(chat, deployment, model, convert(fields)?)
}

fn mistral_body(
    chat: &ChatOperation,
    deployment: &Deployment,
    model: &str,
    input: Object,
) -> Result<Body, OperationError> {
    let messages = &chat.request.messages;
    let mut output = Object::new();
    let selector = Efforts(deployment.anthropic.as_deref().map(|runtime| &runtime.map));
    mistral_options::map_openai_params(
        &input.into_iter().collect::<Vec<_>>(),
        &mut output,
        model,
        &selector,
        mistral_options::STANDALONE_MAX_RECURSE_DEPTH,
    );
    request::transform_request(&request::RequestTransform {
        model,
        messages,
        optional_params: &convert(output)?,
        downloads: &RefuseDownloads,
    })
    .map_err(failed)
}
