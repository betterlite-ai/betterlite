use crate::dispatch::{Dispatch, error::DispatchError};
use betterlite_config::{sections::xai_identity, types::Config};
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::decisions::Json;
use betterlite_openai::compatible_wire::header_map;
use betterlite_openai::mistral_batches::transformation::retrieve_batch;
use betterlite_openai::mistral_files::transformation::file_url;
use betterlite_openai::mistral_identity::auth_headers;
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::xai_batches::transformation::{
    get_xai_api_base, get_xai_auth_headers, xai_batches_url,
};
use betterlite_openai::xai_files::{FilesTarget, files_url};
use betterlite_openai::xai_identity::models_request;
use betterlite_openai::xai_realtime::normalizer::{XaiRealtimeNormalizer, should_drop};
use http::{HeaderMap, Method};
use url::Url;

use crate::api::response_id_traversal::response_id::transcode;
use crate::operation::text_completion::{
    ChatCallAnswer, TextCompletionCallInput, TextCompletionFailure as Failure, TextCompletionResult,
};
use crate::operation::text_stream::TextStreamAnswer;
use betterlite_config::sections::codestral_credentials::Settings;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_openai::codestral_call::error::CodestralCallError;
use betterlite_openai::codestral_call::execute::CodestralCall;
use betterlite_openai::codestral_call::log::{CallLogger, PreCall, StreamPostCall};
use betterlite_openai::codestral_call::plan::{CodestralRequest, Mode, Plan, prepare};
use betterlite_openai::codestral_records::RecordSource;
use betterlite_openai::codestral_records::options::{CodestralSettings, map_params};
use betterlite_openai::codestral_records::reply::{PostCall, PostCallLogger};
use betterlite_openai::mistral_options::ReasoningEffortSelector;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::reasoning_effort_capability::declared::{
    declared_efforts_for_model, effort_from_wire, effort_wire_name,
};
use betterlite_openai::reasoning_effort_capability::nearest_declared_effort;
use betterlite_prompts::factory::PromptFactory;
use chrono::Utc;
use futures_util::stream::{StreamExt as _, TryStreamExt as _};
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::time::Instant;
use uuid::Uuid;
mod tests;

pub struct Efforts<'catalog>(pub Option<&'catalog ModelCostMap>);

impl ReasoningEffortSelector for Efforts<'_> {
    fn accepted_effort(&self, model: &str, requested: &str) -> Option<String> {
        let declared = declared_efforts_for_model(model, "mistral", self.0?)?;
        let level = nearest_declared_effort(effort_from_wire(requested)?, &declared);
        Some(effort_wire_name(level).to_owned())
    }
}

pub fn fim_target(
    explicit: Option<&str>,
    key: Option<&SecretString>,
    options: &mut Object,
    settings: &Settings,
) -> (String, Option<SecretString>) {
    let mut take = |name: &str| options.remove(name)?.as_str().map(str::to_owned);
    let url = explicit
        .map(str::to_owned)
        .or_else(|| take("api_base"))
        .or_else(|| take("base_url"))
        .or_else(|| settings.global_base.clone())
        .unwrap_or_else(|| "https://codestral.mistral.ai/v1/fim/completions".to_owned());
    (url, key.or(settings.fim_key.as_ref()).cloned())
}

struct FimLog;
impl CallLogger for FimLog {
    fn pre_call(&mut self, call: PreCall<'_>) {
        tracing::debug!(bytes = call.input.len(), "Codestral prompt");
    }
    fn stream_post_call(&mut self, call: StreamPostCall<'_>) {
        tracing::debug!(messages = call.input.len(), "Codestral stream");
    }
}
impl PostCallLogger for FimLog {
    fn post_call(&mut self, call: PostCall<'_>) {
        tracing::debug!(bytes = call.original_response.len(), "Codestral reply");
    }
}

pub async fn fim(
    call: &TextCompletionCallInput<'_>,
    model: &str,
    client: &ProxiedClient,
    prompts: &PromptFactory,
    settings: &Settings,
) -> Result<ChatCallAnswer, Failure> {
    let target = &call.deployment;
    let input = call.request;
    let fields: Object = transcode(input).map_err(|error| Failure::internal(&error.to_string()))?;
    let mut params = Object::new();
    map_params(&fields.into_iter().collect::<Vec<_>>(), &mut params);
    let base = Some(target.api_base.as_str()).filter(|url| !url.is_empty());
    let (url, key) = fim_target(base, target.api_key.as_ref(), &mut params, settings);
    let messages: Vec<_> = transcode(&input.prompt.messages())
        .map_err(|error| Failure::new(400, None, error.to_string()))?;
    let request = CodestralRequest {
        api_key: key.as_ref(),
        api_base: Some(&url),
        headers: &input.extra_headers.clone().unwrap_or_default(),
        messages: &messages,
        model,
        optional_params: &params,
        custom_prompts: &BTreeMap::new(),
        settings: &CodestralSettings::default(),
        mode: Mode::Async,
        timeout: target.timeout,
    };
    let plan = prepare(&request, prompts, Utc::now(), &mut FimLog)
        .await
        .map_err(failure)?;
    let executor = CodestralCall {
        client: client.clone(),
    };
    answer(executor, plan).await
}

fn failure(error: CodestralCallError) -> Failure {
    let status = error.status_code().unwrap_or(500);
    Failure::new(status, None, error.to_string())
}

async fn answer(call: CodestralCall, plan: Plan) -> Result<ChatCallAnswer, Failure> {
    let started = Instant::now();
    let source = RecordSource {
        id: Uuid::new_v4(),
        created: Utc::now().timestamp(),
    };
    let upstream_headers = HeaderMap::new();
    if plan.wrapper.is_some() {
        let stream = call
            .stream(plan, source, Box::new(FimLog))
            .map_err(failure)?;
        let body = stream
            .map_err(failure)
            .try_filter_map(|item| async move {
                item.original_chunk
                    .as_ref()
                    .map(transcode)
                    .transpose()
                    .map_err(|error| Failure::internal(&error.to_string()))
            })
            .boxed();
        return Ok(ChatCallAnswer::Streamed(TextStreamAnswer {
            body,
            upstream_headers,
            upstream_time: started.elapsed(),
        }));
    }
    let reply = call
        .complete(&plan, source, &mut FimLog)
        .await
        .map_err(failure)?;
    let response = transcode(&reply).map_err(|error| Failure::internal(&error.to_string()))?;
    Ok(ChatCallAnswer::Buffered(TextCompletionResult {
        response,
        upstream_headers,
        upstream_time: started.elapsed(),
    }))
}

#[derive(Debug, thiserror::Error)]
pub enum NativeError {
    #[error(transparent)]
    Dispatch(#[from] DispatchError),
    #[error("unsupported provider operation")]
    Unsupported,
    #[error("realtime close {0}")]
    Close(u16),
    #[error(transparent)]
    Headers(#[from] http::Error),
    #[error(transparent)]
    Url(#[from] url::ParseError),
    #[error(transparent)]
    Request(#[from] Box<dyn std::error::Error + Send + Sync>),
}

pub enum Read<'id> {
    Models,
    File(&'id str),
    Batch(&'id str),
}

impl Dispatch {
    pub fn xai_event(
        &self,
        id: &str,
        session: &mut XaiRealtimeNormalizer,
        event: Json,
    ) -> Result<Option<Json>, NativeError> {
        if !self.deployment(id)?.litellm_model.starts_with("xai/") {
            return Err(NativeError::Unsupported);
        }
        if should_drop(&event) {
            return Ok(None);
        }
        session
            .normalize(event)
            .map(Some)
            .map_err(|_| NativeError::Close(1009))
    }

    pub async fn read_resource(
        &self,
        id: &str,
        read: Read<'_>,
        config: &Config,
        client: &ProxiedClient,
    ) -> Result<UpstreamResponse, NativeError> {
        let request = self.native_read(id, read, config)?;
        client
            .send_buffered(request)
            .await
            .map_err(|source| NativeError::Request(Box::new(source)))
    }
    pub fn native_read(
        &self,
        id: &str,
        read: Read<'_>,
        config: &Config,
    ) -> Result<OutboundRequest, NativeError> {
        let target = self.deployment(id)?;
        let base = Some(target.api_base.as_str()).filter(|value| !value.is_empty());
        let key = target.api_key.as_ref();
        let identity = &config.sections.xai_identity;
        let resources = &config.sections.mistral_resources;

        let (slug, _) = target
            .litellm_model
            .split_once('/')
            .ok_or(NativeError::Unsupported)?;
        let (url, mut headers) = match (slug, read) {
            ("xai", operation) => xai_read(operation, base, key, identity)?,
            ("mistral", Read::File(file)) => {
                let url = file_url(Some(file), "", base, resources)
                    .map_err(|source| NativeError::Request(Box::new(source)))?;
                let auth = auth_headers(&Headers::new(), key, resources)
                    .map_err(|source| NativeError::Request(Box::new(source)))?;
                (url, header_map(&auth)?)
            }
            ("mistral", Read::Batch(job)) => {
                let request = retrieve_batch(job, base, key, resources)
                    .map_err(|source| NativeError::Request(Box::new(source)))?;
                (request.url, header_map(&request.headers)?)
            }
            _ => return Err(NativeError::Unsupported),
        };
        if let Some(auth) = headers.get_mut("authorization") {
            auth.set_sensitive(true);
        }
        Ok(OutboundRequest {
            method: Method::GET,
            url: Url::parse(&url)?,
            query: Vec::new(),
            headers,
            body: RequestBody::Empty,
            deadline: target.timeout,
        })
    }
}

fn xai_read(
    read: Read<'_>,
    base: Option<&str>,
    key: Option<&SecretString>,
    identity: &xai_identity::Settings,
) -> Result<(String, HeaderMap), Box<dyn std::error::Error + Send + Sync>> {
    let url = match read {
        Read::Models => models_request(key, Some(&get_xai_api_base(base, identity)), identity)?.url,
        Read::File(file) => files_url(base, FilesTarget::File(file), identity)?,
        Read::Batch(job) => xai_batches_url(base, Some(job), "", identity)?,
    };
    Ok((url, get_xai_auth_headers(HeaderMap::new(), key, identity)?))
}
