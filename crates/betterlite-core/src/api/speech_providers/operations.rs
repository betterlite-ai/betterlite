use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use betterlite_config::sections::speech_call::Settings;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_openai::api::speech_provider_contract::TextToSpeechRequestData;
use betterlite_openai::files::records::BinaryContent;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::speech::result::{SpeechResponse, SpeechTransport, read_error_body};
use http::Method;
use http::header::{HeaderMap, HeaderName, HeaderValue};
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use serde_json::Value;
use url::Url;

use super::settings::SpeechProviderSettings;
use crate::api::elevenlabs::speech::auth::{self as eleven_auth, SpeechKeys};
use crate::api::elevenlabs::speech::endpoint as eleven_endpoint;
use crate::api::elevenlabs::speech::error::SpeechError as ElevenSpeechError;
use crate::api::elevenlabs::speech::request as eleven_request;
use crate::api::polly::speech::credentials::CredentialResolver;
use crate::api::polly::speech::error::SpeechError as PollySpeechError;
use crate::api::polly::speech::region::RegionEnvironment;
use crate::api::polly::speech::request::{
    self as polly_request, Dispatch as PollyDispatch, SignedRequest,
};
use crate::api::speech_call::error::SpeechCallError;
use crate::api::speech_call::operations::{SpeechOperation, SpeechOperations};
use crate::api::speech_call::service::SPEECH_BODY_LIMIT;

// The speech operations this composition serves: every one posts once and returns the provider's bytes.
pub struct ProviderSpeechOperations<'deps, T> {
    pub transport: &'deps T,
    pub settings: &'deps Settings,
    pub providers: &'deps SpeechProviderSettings,
    pub environment: &'deps BTreeMap<String, String>,
    pub credentials: Option<&'deps dyn CredentialResolver>,
}

impl<T> SpeechOperations for ProviderSpeechOperations<'_, T>
where
    T: SpeechTransport + Sync,
{
    async fn execute(
        &self,
        operation: SpeechOperation<'_>,
    ) -> Result<BinaryContent, SpeechCallError> {
        match operation.provider.as_str() {
            "elevenlabs" => self.elevenlabs(&operation).await,
            "aws_polly" => self.polly(&operation).await,
            other => Err(SpeechCallError::Internal {
                message: format!("the speech operations do not serve the provider {other}"),
            }),
        }
    }
}

impl<T> ProviderSpeechOperations<'_, T>
where
    T: SpeechTransport + Sync,
{
    // The ElevenLabs branch's own call: validate_environment, get_complete_url, transform_request, then one post.
    async fn elevenlabs(
        &self,
        operation: &SpeechOperation<'_>,
    ) -> Result<BinaryContent, SpeechCallError> {
        let mut headers = text_headers(operation.extra_headers.as_ref())?;
        let explicit = operation
            .litellm_params
            .get("api_key")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(SecretString::from);
        let keys = SpeechKeys {
            explicit: explicit.as_ref(),
            global_api_key: self.settings.api_key.as_ref(),
            global_openai_key: self.settings.openai_key.as_ref(),
            environment: self.providers.elevenlabs_api_key.as_ref(),
        };
        headers = eleven_auth::validate_environment(&headers, &keys).map_err(eleven_failure)?;
        let url = eleven_endpoint::complete_url(
            operation.api_base.as_deref(),
            &self.providers.elevenlabs_api_base,
            &operation.litellm_params,
        )
        .map_err(eleven_failure)?;
        let request = eleven_request::transform_request(
            &operation.model,
            &operation.input,
            &operation.optional_params,
        );
        if let Some(supplied) = request.headers.as_ref() {
            for (name, value) in supplied {
                headers.insert(name.clone(), value.clone());
            }
        }
        let body = request.dict_body.ok_or_else(|| SpeechCallError::Internal {
            message: String::from("the ElevenLabs request carries no JSON body"),
        })?;
        let payload = serde_json::to_vec(&body).map_err(|source| SpeechCallError::Internal {
            message: source.to_string(),
        })?;
        self.send(
            operation,
            &url,
            header_map(&headers)?,
            RequestBody::Json(payload),
        )
        .await
    }

    // The Polly branch: dispatch resolves the signing region, the body is signed, then one post of those bytes.
    async fn polly(
        &self,
        operation: &SpeechOperation<'_>,
    ) -> Result<BinaryContent, SpeechCallError> {
        let dispatched = polly_request::dispatch(PollyDispatch {
            voice: operation.voice.as_ref(),
            optional_params: operation.optional_params.clone(),
            litellm_params: operation.litellm_params.clone(),
            kwargs: &operation.kwargs,
            api_base: operation.api_base.as_deref(),
            api_key: operation
                .api_key
                .as_ref()
                .map(|key| key.expose_secret().as_str()),
            environment: RegionEnvironment {
                region_name: self.environment.get("AWS_REGION_NAME").map(String::as_str),
                region: self.environment.get("AWS_REGION").map(String::as_str),
            },
        })
        .map_err(polly_failure)?;
        let Some(credentials) = self.credentials else {
            return Err(SpeechCallError::Sdk {
                class: "Exception",
                message: String::from("the AWS Polly credentials could not be resolved"),
            });
        };
        let signed = polly_request::transform_request(
            &SignedRequest {
                input: &operation.input,
                voice: dispatched.voice.as_deref(),
                optional_params: &dispatched.optional_params,
                litellm_params: &dispatched.litellm_params,
                now: SystemTime::now(),
            },
            credentials,
        )
        .await
        .map_err(polly_failure)?;
        let TextToSpeechRequestData {
            dict_body: _dict_body,
            ssml_body,
            headers,
        } = signed.data;
        let payload = ssml_body.ok_or_else(|| SpeechCallError::Internal {
            message: String::from("the AWS Polly request carries no signed body"),
        })?;
        self.send(
            operation,
            &signed.url,
            header_map(&headers.unwrap_or_default())?,
            RequestBody::Bytes {
                content_type: HeaderValue::from_static("application/json"),
                data: payload.into_bytes(),
            },
        )
        .await
    }

    async fn send(
        &self,
        operation: &SpeechOperation<'_>,
        url: &str,
        headers: HeaderMap,
        body: RequestBody,
    ) -> Result<BinaryContent, SpeechCallError> {
        let deadline =
            Duration::try_from_secs_f64(operation.timeout_seconds).map_err(|_invalid| {
                SpeechCallError::Internal {
                    message: format!(
                        "timeout must be a non-negative number of seconds, got {}",
                        operation.timeout_seconds
                    ),
                }
            })?;
        let parsed = Url::parse(url).map_err(|source| SpeechCallError::Sdk {
            class: "APIConnectionError",
            message: source.to_string(),
        })?;
        let reply = self
            .transport
            .send(OutboundRequest {
                method: Method::POST,
                url: parsed,
                query: Vec::new(),
                headers,
                body,
                deadline,
            })
            .await
            .map_err(|source| SpeechCallError::Sdk {
                class: "APIConnectionError",
                message: source.to_string(),
            })?;
        if !(200..300).contains(&reply.status) {
            let status = reply.status;
            let body = read_error_body(reply.body).await;
            return Err(SpeechCallError::Provider {
                status,
                message: String::from_utf8_lossy(&body).into_owned(),
                error_type: None,
                param: None,
                code: None,
            });
        }
        let response = SpeechResponse::from(reply);
        let status = response.status;
        let headers = response.headers.clone();
        let body = response
            .content(SPEECH_BODY_LIMIT)
            .await
            .map_err(SpeechCallError::from)?;
        Ok(BinaryContent {
            status,
            headers,
            body,
        })
    }
}

// extra_headers reaches the provider as an httpx header dict: a name with a non-text value is a type error.
fn text_headers(extra: Option<&Object>) -> Result<IndexMap<String, String>, SpeechCallError> {
    let Some(extra) = extra else {
        return Ok(IndexMap::new());
    };
    let mut headers = IndexMap::new();
    for (name, value) in extra {
        let text = value.as_str().ok_or_else(|| SpeechCallError::Sdk {
            class: "ValueError",
            message: format!("the extra_headers value for {name} must be a string"),
        })?;
        headers.insert(name.clone(), text.to_owned());
    }
    Ok(headers)
}

fn header_map(headers: &IndexMap<String, String>) -> Result<HeaderMap, SpeechCallError> {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let header_name =
            HeaderName::from_bytes(name.as_bytes()).map_err(|source| SpeechCallError::Sdk {
                class: "OpenAIError",
                message: source.to_string(),
            })?;
        let header_value = HeaderValue::from_str(value).map_err(|source| SpeechCallError::Sdk {
            class: "OpenAIError",
            message: source.to_string(),
        })?;
        map.insert(header_name, header_value);
    }
    Ok(map)
}

// LiteLLM's ElevenLabs helpers raise ValueError for every refusal they detect themselves.
fn eleven_failure(error: ElevenSpeechError) -> SpeechCallError {
    SpeechCallError::Sdk {
        class: "ValueError",
        message: error.to_string(),
    }
}

// The region check raises ValueError; signing and credential acquisition surface as the botocore exception.
fn polly_failure(error: PollySpeechError) -> SpeechCallError {
    let class = match &error {
        PollySpeechError::InvalidRegion { .. } | PollySpeechError::WrongType { .. } => "ValueError",
        PollySpeechError::Signing(_) | PollySpeechError::Credentials { .. } => "Exception",
    };
    SpeechCallError::Sdk {
        class,
        message: error.to_string(),
    }
}
