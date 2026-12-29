mod elevenlabs;
mod minimax;
mod polly;
mod runway;
mod transport;

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::mem;

use betterlite_config::sections::speech_call::Settings;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse, timed_out};
use betterlite_openai::files::records::BinaryContent;
use betterlite_openai::files::transport::StreamReply;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::speech::error::SpeechError;
use betterlite_openai::speech::result::{SpeechResponse, SpeechTransport};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use futures_util::{StreamExt as _, stream};
use http::HeaderMap;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};

use super::config_source::eden_request;
use super::live_reads::{AudioProvider, CallValues, lookup, provider_answers};
use super::runway_config::separate_versions;
use super::{MINIMAX_CONNECTION, retry_error, retry_submission};
use crate::api::polly::speech::credentials::CredentialResolver;
use crate::api::runway::tasks::poll::TaskTransport;
use crate::api::runway::video_lifecycle::artifact::ArtifactTransport;
use crate::api::speech_call::error::SpeechCallError;
use crate::api::speech_call::operations::{SpeechOperation, SpeechOperations};
use crate::api::speech_call::service::SPEECH_BODY_LIMIT;

pub struct SpeechClients<'call, Fresh> {
    pub shared: &'call ProxiedClient,
    pub tasks: &'call ProxiedClient,
    pub shared_poll: Option<(&'call str, ProxiedClient)>,
    pub deployment: Option<&'call str>,
    pub httpx: bool,
    pub runway_versions: &'call [String],
    pub fresh: Fresh,
}

impl<Fresh, Retry> SpeechTransport for SpeechClients<'_, Fresh>
where
    Fresh: Fn() -> Retry + Sync,
    Retry: Future<Output = Option<ProxiedClient>> + Send,
{
    async fn send(&self, mut request: OutboundRequest) -> Result<StreamReply, TransportError> {
        if self.httpx {
            separate_versions(&mut request.headers, self.runway_versions)?;
        }
        let Some(id) = self.deployment.filter(|_| !self.shared.network_mock) else {
            return SpeechTransport::send(self.shared, request).await;
        };
        let client = self.shared.deployments.get(id).unwrap_or(self.shared);
        let RequestBody::Json(data) = &request.body else {
            return SpeechTransport::send(client, request).await;
        };
        // Only the JSON submissions are replayable. Leave the original intact for a fresh connection.
        let first = OutboundRequest {
            method: request.method.clone(),
            url: request.url.clone(),
            query: request.query.clone(),
            headers: request.headers.clone(),
            body: RequestBody::Json(data.clone()),
            deadline: request.deadline,
        };
        let result = post(client, first).await;
        let Err(error) = &result else {
            return result;
        };
        if !retry_submission(client, &request.url, error, self.httpx) {
            return result;
        }
        let Some(fresh) = (self.fresh)().await else {
            return result;
        };
        // LiteLLM's timeout handler only surrounds the initial attempt.
        post(&fresh, request).await.map_err(retry_error)
    }
}

async fn post(
    client: &ProxiedClient,
    mut request: OutboundRequest,
) -> Result<StreamReply, TransportError> {
    // The client enforces connect and idle timeouts independently of this safety bound.
    request.deadline = TransportLimits::DEFAULT.read_timeout;
    let reply = client
        .send_following(request)
        .await?
        .buffered(SPEECH_BODY_LIMIT)
        .await?;
    Ok(StreamReply {
        status: reply.status,
        headers: reply.headers,
        body: stream::once(ready(Ok(reply.body))).boxed(),
    })
}

pub struct ProviderSpeechOperations<'deps, T> {
    pub transport: &'deps T,
    pub settings: &'deps Settings,
    pub secrets: &'deps LiveSecrets,
    pub credentials: Option<&'deps dyn CredentialResolver>,
}

impl<T> SpeechOperations for ProviderSpeechOperations<'_, T>
where
    T: SpeechTransport + TaskTransport + ArtifactTransport,
{
    async fn execute(
        &self,
        operation: SpeechOperation<'_>,
    ) -> Result<BinaryContent, SpeechCallError> {
        let request = match operation.provider.as_str() {
            "edenai" => eden_request(&operation, self.settings, self.secrets).await?,
            "minimax" => return minimax::send(self, &operation).await,
            "runwayml" => return runway::send(self, operation).await,
            "elevenlabs" => {
                let key = elevenlabs::explicit_key(&operation);
                let call = CallValues {
                    api_key: key.as_ref(),
                    api_base: operation.api_base.as_deref(),
                    settings_keys: [
                        self.settings.api_key.as_ref(),
                        self.settings.openai_key.as_ref(),
                    ],
                    explicit_region: false,
                };
                let answers =
                    speech_answers(AudioProvider::ElevenLabsSpeech, &call, self.secrets).await?;
                elevenlabs::request(&operation, &call, &answers)?
            }
            "aws_polly" => {
                let call = polly::call_values(&operation)?;
                let answers = speech_answers(AudioProvider::AwsPolly, &call, self.secrets).await?;
                polly::request(&operation, &answers, self.credentials).await?
            }
            other => {
                return Err(SpeechCallError::Internal {
                    message: format!("the speech operations do not serve the provider {other}"),
                });
            }
        };
        let reply = self
            .transport
            .send(request)
            .await
            .map_err(|source| SpeechCallError::Sdk {
                class: "APIConnectionError",
                message: source.to_string(),
            })?;
        transport::content(reply).await
    }
}

async fn submit<T>(
    client: &T,
    request: OutboundRequest,
    provider: &str,
) -> Result<UpstreamResponse, SpeechCallError>
where
    T: SpeechTransport,
{
    let mut reply = client.send(request).await.map_err(|source| {
        let message = source.to_string();
        if let TransportError::ConnectTimeout(_) | TransportError::Deadline(_) = source {
            provider_error(408, message)
        } else if provider == "runwayml" {
            provider_error(500, message)
        } else {
            SpeechCallError::Sdk {
                class: MINIMAX_CONNECTION,
                message,
            }
        }
    })?;
    let status = reply.status;
    let headers = mem::take(&mut reply.headers);
    let body = SpeechResponse::from(reply)
        .content(SPEECH_BODY_LIMIT)
        .await
        .map_err(body_error)?;
    if !(200..300).contains(&status) {
        let message = String::from_utf8(body)
            .unwrap_or_else(|source| format!("the upstream error body is not UTF-8: {source}"));
        return Err(provider_error(status, message));
    }
    Ok(UpstreamResponse {
        status,
        headers,
        body,
    })
}

fn body_error(error: SpeechError) -> SpeechCallError {
    if let SpeechError::Body { source } = error {
        let failure = timed_out(source);
        if matches!(failure, HttpError::Timeout) {
            return provider_error(408, failure.to_string());
        }
        SpeechCallError::from(SpeechError::Body { source: failure })
    } else {
        SpeechCallError::from(error)
    }
}

pub(super) fn json_request(
    timeout: f64,
    url: &str,
    headers: HeaderMap,
    body: &Object,
) -> Result<OutboundRequest, SpeechCallError> {
    let payload = serde_json::to_vec(body).map_err(|error| SpeechCallError::Internal {
        message: error.to_string(),
    })?;
    transport::request(timeout, url, headers, RequestBody::Json(payload))
}

pub(super) fn extra_headers(extra: Option<&Object>) -> Result<HeaderMap, SpeechCallError> {
    let fields = extra.into_iter().flatten().map(|(name, value)| {
        let text = value.as_str().ok_or_else(|| SpeechCallError::Sdk {
            class: "ValueError",
            message: format!("extra_headers.{name} must be a string"),
        })?;
        Ok((name.clone(), text.to_owned()))
    });
    let headers = fields.collect::<Result<IndexMap<_, _>, SpeechCallError>>()?;
    check_extra_headers(&headers)?;
    transport::header_map(&headers)
}

// Match the chat request budget, leaving capacity for authentication and transport headers.
pub fn check_extra_headers(headers: &IndexMap<String, String>) -> Result<(), SpeechCallError> {
    let remaining = headers
        .iter()
        .try_fold(0x0000_F000_usize, |bytes, (name, value)| {
            bytes.checked_sub(name.len())?.checked_sub(value.len())
        });
    if headers.len() > 1024 || remaining.is_none() {
        return Err(SpeechCallError::BadRequest {
            message: String::from("the speech request headers exceed the size limit"),
        });
    }
    Ok(())
}

pub(super) fn call_key(operation: &SpeechOperation<'_>) -> Option<SecretString> {
    operation
        .api_key
        .as_ref()
        .filter(|key| !key.expose_secret().is_empty())
        .cloned()
        .or_else(|| elevenlabs::explicit_key(operation))
}

pub(super) fn call_base<'call>(operation: &'call SpeechOperation<'_>) -> Option<&'call str> {
    operation
        .api_base
        .as_deref()
        .filter(|base| !base.is_empty())
        .or_else(|| {
            operation
                .litellm_params
                .get("api_base")?
                .as_str()
                .filter(|base| !base.is_empty())
        })
}

pub(super) const fn provider_error(status: u16, message: String) -> SpeechCallError {
    SpeechCallError::Provider {
        status,
        message,
        error_type: None,
        param: None,
        code: None,
    }
}

async fn speech_answers(
    provider: AudioProvider,
    call: &CallValues<'_>,
    secrets: &LiveSecrets,
) -> Result<BTreeMap<String, String>, SpeechCallError> {
    provider_answers(provider, call, secrets)
        .await
        .map_err(|error| SpeechCallError::Internal {
            message: provider.lookup_failure(call, &error),
        })
}
