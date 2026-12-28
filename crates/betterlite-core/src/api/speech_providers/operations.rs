mod elevenlabs;
mod minimax;
mod polly;
pub mod runway;
mod transport;

use std::collections::BTreeMap;
use std::mem;

use betterlite_config::sections::speech_call::Settings;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_openai::files::records::BinaryContent;
use betterlite_openai::files::transport::StreamReply;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::speech::result::SpeechTransport;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use http::HeaderMap;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};

use super::live_reads::{AudioProvider, CallValues, provider_answers};
use crate::api::polly::speech::credentials::CredentialResolver;
use crate::api::runway::tasks::poll::TaskTransport;
use crate::api::runway::video_lifecycle::artifact::ArtifactTransport;
use crate::api::speech_call::error::SpeechCallError;
use crate::api::speech_call::operations::{SpeechOperation, SpeechOperations};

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
        let reply = send(self.transport, request).await?;
        transport::content(reply).await
    }
}

async fn send<T: SpeechTransport>(
    client: &T,
    request: OutboundRequest,
) -> Result<StreamReply, SpeechCallError> {
    client
        .send(request)
        .await
        .map_err(|source| SpeechCallError::Sdk {
            class: "APIConnectionError",
            message: source.to_string(),
        })
}

async fn submit<T: SpeechTransport>(
    client: &T,
    request: OutboundRequest,
) -> Result<UpstreamResponse, SpeechCallError> {
    let mut reply = send(client, request).await?;
    let headers = mem::take(&mut reply.headers);
    let response = transport::content(reply).await?;
    Ok(UpstreamResponse {
        status: response.status,
        headers,
        body: response.body,
    })
}

fn json_request(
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

fn extra_headers(extra: Option<&Object>) -> Result<HeaderMap, SpeechCallError> {
    let fields = extra.into_iter().flatten().map(|(name, value)| {
        let text = value.as_str().ok_or_else(|| SpeechCallError::Sdk {
            class: "ValueError",
            message: format!("extra_headers.{name} must be a string"),
        })?;
        Ok((name.clone(), text.to_owned()))
    });
    let headers = fields.collect::<Result<IndexMap<_, _>, SpeechCallError>>()?;
    transport::header_map(&headers)
}

async fn lookup(
    secrets: &LiveSecrets,
    names: &[&str],
) -> Result<Option<SecretString>, SpeechCallError> {
    secrets
        .first_str(names)
        .await
        .map_err(|source| SpeechCallError::Internal {
            message: format!("reading {} failed: {source}", names.join(" or ")),
        })
}

fn call_key(operation: &SpeechOperation<'_>) -> Option<SecretString> {
    operation
        .api_key
        .as_ref()
        .filter(|key| !key.expose_secret().is_empty())
        .cloned()
        .or_else(|| elevenlabs::explicit_key(operation))
}

fn call_base<'call>(operation: &'call SpeechOperation<'_>) -> Option<&'call str> {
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

const fn provider_error(status: u16, message: String) -> SpeechCallError {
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
