use crate::dispatch::{Dispatch, error::DispatchError};
use betterlite_config::{sections::codestral_credentials::Settings, types::Config};
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::{ChatDeployment, DeploymentError};
use betterlite_openai::compatible_wire::header_map;
use betterlite_openai::mistral_batches::error::MistralBatchesError;
use betterlite_openai::mistral_batches::transformation::retrieve_batch;
use betterlite_openai::mistral_files::decode::MistralDecodeError;
use betterlite_openai::mistral_files::error::MistralFilesError;
use betterlite_openai::mistral_files::transformation::{file_url, list_request};
use betterlite_openai::mistral_identity::auth_headers;
use betterlite_openai::mistral_identity::error::MistralIdentityError;
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::realtime::error::RealtimeError;
use betterlite_openai::xai_batches::error::XaiBatchesError;
use betterlite_openai::xai_batches::transformation::{get_xai_auth_headers, xai_batches_url};
use betterlite_openai::xai_files::error::XaiFilesError;
use betterlite_openai::xai_files::{FilesTarget, files_url};
use betterlite_openai::xai_identity::error::XaiIdentityError;
use betterlite_openai::xai_identity::models_request;
use betterlite_openai::xai_tokens::error::XaiOauthError;
use http::{HeaderMap, Method};
use url::Url;

use crate::api::response_id_traversal::response_id::transcode;
use crate::operation::text_completion::{
    ChatCallAnswer, TextCompletionCallInput, TextCompletionFailure as Failure, TextCompletionResult,
};
use crate::operation::text_stream::{TextStreamAnswer, TextStreamFailure};
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_openai::codestral_call::error::CodestralCallError;
use betterlite_openai::codestral_call::execute::CodestralCall;
use betterlite_openai::codestral_call::log::{CallLogger, PreCall, StreamPostCall};
use betterlite_openai::codestral_call::plan::{CodestralRequest, Mode, Plan, prepare};
use betterlite_openai::codestral_records::RecordSource;
use betterlite_openai::codestral_records::options::CodestralSettings;
use betterlite_openai::codestral_records::reply::{PostCall, PostCallLogger};
use betterlite_openai::mistral_options::ReasoningEffortSelector;
use betterlite_openai::reasoning_effort_capability::declared::{
    declared_efforts_for_model, effort_from_wire, effort_wire_name,
};
use betterlite_openai::reasoning_effort_capability::nearest_declared_effort;
use betterlite_prompts::factory::PromptFactory;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use chrono::Utc;
use futures_util::stream::{StreamExt as _, TryStreamExt as _};
use secrecy::SecretString;
use std::time::{Duration, Instant};
use uuid::Uuid;
pub mod dispatch;
pub mod native;
pub mod oauth;
pub mod resources;
mod tests;

pub struct Efforts<'catalog>(pub Option<&'catalog ModelCostMap>);

impl ReasoningEffortSelector for Efforts<'_> {
    fn accepted_effort(&self, model: &str, requested: &str) -> Option<String> {
        let declared = declared_efforts_for_model(model, "mistral", self.0?)?;
        let level = nearest_declared_effort(effort_from_wire(requested)?, &declared);
        Some(effort_wire_name(level).to_owned())
    }
}

pub mod fim;
use fim::options;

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
    client: ProxiedClient,
    prompts: &PromptFactory,
    (settings, secrets): (&Settings, &LiveSecrets),
) -> Result<ChatCallAnswer, Failure> {
    let target = &call.deployment;
    let input = call.request;
    let mut params = options(input)?;
    let base = Some(target.api_base.as_str()).filter(|url| !url.is_empty());
    let resolved = fim::resolve_key(target.api_key.as_ref(), settings, secrets).await?;
    let (url, key) = fim::fim_target(base, resolved, &mut params, settings);
    fim::validate_origin(&url, base, settings)?;
    let messages: Vec<_> = transcode(&input.prompt.messages())
        .map_err(|error| Failure::new(400, None, error.to_string()))?;
    // main.py hands the handler no user headers, so the FIM call carries only its bearer credential
    let headers = Headers::new();
    // completion() keys the custom prompt template by the model the codestral handler receives
    let templates = fim::custom_prompts(input, model)?;
    // the body's timeout is the call's deadline; the deployment's applies only when the body names none
    let timeout = input
        .timeout
        .map(Duration::try_from_secs_f64)
        .transpose()
        .map_err(|error| Failure::new(400, None, format!("invalid timeout: {error}")))?
        .unwrap_or(target.timeout);
    let request = CodestralRequest {
        api_key: key.as_ref(),
        api_base: Some(&url),
        headers: &headers,
        messages: &messages,
        model,
        optional_params: &params,
        custom_prompts: &templates,
        settings: &CodestralSettings::default(),
        mode: Mode::Async,
        timeout,
    };
    let plan = prepare(&request, prompts, Utc::now(), &mut FimLog).await?;
    answer(CodestralCall { client }, plan).await
}

impl From<CodestralCallError> for Failure {
    fn from(error: CodestralCallError) -> Self {
        Self::new(error.status_code().unwrap_or(500), None, error.to_string())
    }
}

async fn answer(call: CodestralCall, plan: Plan) -> Result<ChatCallAnswer, Failure> {
    let started = Instant::now();
    let source = RecordSource {
        id: Uuid::new_v4(),
        created: Utc::now().timestamp(),
    };
    let upstream_headers = HeaderMap::new();
    if plan.wrapper.is_some() {
        let stream = call.stream(plan, source, Box::new(FimLog))?;
        let body = stream
            .map_err(|error| TextStreamFailure::Codestral(Box::new(error)))
            .try_filter_map(|item| async move {
                item.original_chunk
                    .as_ref()
                    .map(transcode)
                    .transpose()
                    .map_err(TextStreamFailure::from)
            })
            .boxed();
        return Ok(ChatCallAnswer::Streamed(TextStreamAnswer {
            body,
            upstream_headers,
            upstream_time: started.elapsed(),
        }));
    }
    let reply = call.complete(&plan, source, &mut FimLog).await?;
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
    Url(#[from] url::ParseError),
    #[error(transparent)]
    Header(#[from] http::Error),
    #[error(transparent)]
    Encode(#[from] serde_json::Error),
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error(transparent)]
    Realtime(#[from] RealtimeError),
    #[error(transparent)]
    Deployment(#[from] DeploymentError),
    #[error(transparent)]
    XaiOauth(#[from] XaiOauthError),
    #[error(transparent)]
    XaiIdentity(#[from] XaiIdentityError),
    #[error(transparent)]
    XaiBatches(#[from] XaiBatchesError),
    #[error(transparent)]
    XaiFiles(#[from] XaiFilesError),
    #[error(transparent)]
    MistralIdentity(#[from] MistralIdentityError),
    #[error(transparent)]
    MistralDecode(#[from] MistralDecodeError),
    #[error(transparent)]
    MistralFiles(#[from] MistralFilesError),
    #[error(transparent)]
    MistralBatches(#[from] MistralBatchesError),
}

pub enum Read<'id> {
    Models,
    List(Option<&'id str>),
    File(FilesTarget<'id>),
    Batch(&'id str),
}

async fn send(
    target: &ChatDeployment,
    client: &ProxiedClient,
    (url, mut headers, query): Address,
    method: Method,
    body: RequestBody,
) -> Result<UpstreamResponse, NativeError> {
    if let Some(auth) = headers.get_mut("authorization") {
        auth.set_sensitive(true);
    }
    let request = OutboundRequest {
        method,
        url: Url::parse(&url)?,
        query,
        headers,
        body,
        deadline: target.timeout,
    };
    client
        .send_buffered(request)
        .await
        .map_err(NativeError::from)
}

type Address = (String, HeaderMap, Vec<(String, String)>);
fn resource(
    target: &ChatDeployment,
    read: Read<'_>,
    config: &Config,
) -> Result<Option<Address>, NativeError> {
    let base = Some(target.api_base.as_str()).filter(|url| !url.is_empty());
    let key = target.api_key.as_ref();
    let xai = &config.sections.xai_identity;
    let resources = &config.sections.mistral_resources;
    let slug = target.litellm_model.split('/').next();
    let address = match (slug, read) {
        (Some("xai"), operation) => {
            let url = match operation {
                Read::Models => models_request(key, base, xai)?.url,
                Read::List(_) => files_url(base, FilesTarget::Collection, xai)?,
                Read::File(file) => files_url(base, file, xai)?,
                Read::Batch(job) => xai_batches_url(base, Some(job), "", xai)?,
            };
            (
                url,
                get_xai_auth_headers(HeaderMap::new(), key, xai)?,
                Vec::new(),
            )
        }
        (Some("mistral"), Read::List(purpose)) => {
            let (url, query) = list_request(purpose, base, resources)?;
            let auth = auth_headers(&Headers::new(), key, resources)?;
            (url, header_map(&auth)?, query)
        }
        (Some("mistral"), Read::File(file)) => {
            let url = match file {
                FilesTarget::Collection => list_request(None, base, resources)?.0,
                FilesTarget::File(id) => file_url(Some(id), "", base, resources)?,
                FilesTarget::Content(id) => file_url(Some(id), "/content", base, resources)?,
            };
            let auth = auth_headers(&Headers::new(), key, resources)?;
            (url, header_map(&auth)?, Vec::new())
        }
        (Some("mistral"), Read::Batch(job)) => {
            let request = retrieve_batch(job, base, key, resources)?;
            (request.url, header_map(&request.headers)?, Vec::new())
        }
        _ => return Ok(None),
    };
    Ok(Some(address))
}
