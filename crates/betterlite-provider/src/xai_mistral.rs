pub mod audio;
mod body;
mod failure;
mod search;
mod target;
mod tests;

use crate::openai_dispatch::OpenAi;
use crate::operation::{
    ChatCompletion, ChatOperation, OperationError, OperationRequest, OperationResult, RequestKind,
    success,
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
use betterlite_openai::chat::response::ChatUsage;
use betterlite_openai::chat_choices::endpoint::complete_url;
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
use betterlite_prompts::arguments::json::{Json, Object as Body};
use http::Method;
use serde::Serialize;
use serde_json::Number;
use std::str::FromStr as _;
use std::sync::Arc;
use url::Url;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct XaiMistral;
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct XaiMistralRequest;
pub enum XaiMistralResult {
    Models(Vec<String>),
}
#[derive(Debug, Clone)]
pub struct XaiMistralPrepared {
    chat: Box<PreparedChat>,
    xai: bool,
    stream: bool,
    // the call selected xAI OAuth credentials instead of an API key
    oauth: bool,
    search: Option<String>,
    failure: Option<Arc<failure::Failure>>,
}

impl XaiMistralPrepared {
    fn post_failure(&self, error: &OperationError) {
        if let Some(log) = &self.failure {
            log.post(error);
        }
    }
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

// LiteLLM checks every embedding name against Mistral's encoding_format-only list before mapping
fn validate_embedding_fields<T: Serialize>(
    request: &T,
    model: &str,
    deployment: &Deployment,
) -> Result<(), OperationError> {
    let fields = request_fields(request, "embeddings")?;
    let (policy, _call_drop) = parameter_policy(&fields, deployment)?;
    let mut unsupported = Vec::new();
    for name in EMBEDDING_STANDARD_NAMES {
        if MistralEmbeddingConfig::SUPPORTED_PARAMS.contains(name) {
            continue;
        }
        if fields
            .get(*name)
            .is_none_or(|value| matches!(value, JsonValue::Null))
        {
            continue;
        }
        if policy
            .additional_drop_params
            .iter()
            .any(|dropped| dropped.as_str() == *name)
        {
            continue;
        }
        unsupported.push((*name).to_owned());
    }
    if unsupported.is_empty() || policy.drop_params {
        return Ok(());
    }
    Err(OperationError::Parameters {
        source: ParameterError::Unsupported {
            model: model.to_owned(),
            names: unsupported,
        },
    })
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
        if slug == "xai" && matches!(request, OperationRequest::XaiMistral(_)) {
            return target::models(deployment);
        }
        let resolved = target::resolve(deployment, slug)?;
        match request.kind() {
            RequestKind::Chat(chat) => prepare_chat(chat, &resolved, model, slug, false),
            RequestKind::Stream(chat) => prepare_chat(chat, &resolved, model, slug, true),
            RequestKind::Embedding(input) if slug == "mistral" => {
                let mut embedding = input.clone();
                model.clone_into(&mut embedding.model);
                validate_embedding_fields(&input.request, model, &resolved)?;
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
        let signed = target::sign(plan, deployment, client)
            .await
            .inspect_err(|error| plan.post_failure(error))?;
        if let Some(model) = &plan.search {
            return search::execute(&signed, client, deployment, model).await;
        }
        let upstream = signed
            .send(client, plan.stream)
            .await
            .inspect_err(|error| plan.post_failure(error))?;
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
        let PreparedRequest::XaiMistral(plan) = prepared else {
            return Err(unavailable());
        };
        let answer = match upstream {
            Upstream::Streaming(stream) => return Ok(OperationResult::Stream(Box::new(stream))),
            Upstream::Buffered(raw) => {
                success(raw).inspect_err(|error| plan.post_failure(error))?
            }
            Upstream::Anthropic(_) => return Err(unavailable()),
        };
        if plan.chat.http.method == Method::GET {
            let names = decode_xai_models(answer.status, &answer.body)
                .map_err(|error| failed(error.to_string()))?;
            return Ok(OperationResult::XaiMistral(XaiMistralResult::Models(names)));
        }
        let reply = if plan.xai {
            let answered =
                response::transform_response(&response::ReplyInput { body: &answer.body })
                    .map_err(|error| failed(error.to_string()))
                    .inspect_err(|error| plan.post_failure(error))?;
            let mut response = answered.response;
            carry_xai_usage(&mut response.usage, &answered.usage)?;
            response
        } else {
            convert(
                reply::decode_mistral_chat(&answer.body)
                    .map_err(|error| failed(error.to_string()))?
                    .value,
            )?
        };
        let result = reply.for_client(plan.chat.client_model.as_deref());
        Ok(OperationResult::Chat(ChatCompletion::OpenAi(Box::new(
            result,
        ))))
    }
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

fn prepare_chat(
    chat: &ChatOperation,
    deployment: &Deployment,
    model: &str,
    slug: &str,
    stream: bool,
) -> Result<PreparedRequest, OperationError> {
    let xai = slug == "xai";
    let search = (xai
        && chat
            .request
            .passthrough
            .get("web_search_options")
            .is_some_and(|options| !options.is_null()))
    .then(|| model.replace("responses/", ""));
    let oauth = xai
        && chat
            .request
            .passthrough
            .get("use_xai_oauth")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
    let failure = if xai && search.is_none() {
        Some(Arc::new(failure::Failure::new(chat, model)?))
    } else {
        None
    };
    let built = prepare_http(chat, deployment, model, search.as_deref(), stream);
    let http = built.inspect_err(|error| {
        if let Some(log) = &failure {
            log.post(error);
        }
    })?;
    let prepared = PreparedChat {
        http,
        retry: TransformRetry::DISABLED,
        client_model: chat.request.model.clone(),
    };
    Ok(PreparedRequest::XaiMistral(XaiMistralPrepared {
        chat: Box::new(prepared),
        xai,
        stream,
        oauth,
        search,
        failure,
    }))
}
fn payload(
    chat: &ChatOperation,
    deployment: &Deployment,
    model: &str,
    search_model: Option<&str>,
    stream: bool,
) -> Result<(Url, Vec<u8>), OperationError> {
    if let Some(name) = search_model {
        let body = search::kwargs(chat, name, stream)?;
        return Ok((deployment.endpoint_for("responses"), body));
    }
    let mut data = body::chat_body(chat, deployment, model)?;
    if stream {
        data.insert("stream".to_owned(), Json::Bool(true));
    }
    let body = serde_json::to_vec(&data).map_err(|source| OperationError::Encode { source })?;
    let url = Url::parse(&complete_url(Some(&deployment.api_base)))
        .map_err(|error| failed(error.to_string()))?;
    Ok((url, body))
}

fn prepare_http(
    chat: &ChatOperation,
    deployment: &Deployment,
    model: &str,
    search: Option<&str>,
    stream: bool,
) -> Result<PreparedHttp, OperationError> {
    let headers = target::headers(deployment, chat)?;
    let (url, body) = payload(chat, deployment, model, search, stream)?;
    Ok(PreparedHttp {
        method: Method::POST,
        url,
        headers,
        body,
        deadline: deployment.timeout,
        body_limit: None,
    })
}
