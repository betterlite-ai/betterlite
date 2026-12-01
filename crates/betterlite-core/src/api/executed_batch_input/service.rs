use std::error::Error;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use betterlite_auth::request_body_safety::{
    FormMetadataExtractor, ModelGrantLookup, RequestBodySafety, is_request_body_safe,
};
use betterlite_config::sections::provider_url_destination::pattern::AllowedDestination;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::ResolutionContext;
use secrecy::ExposeSecret as _;
use thiserror::Error;

use crate::api::api_boundaries::{ApiLimitError, ApiLimits};
use crate::api::model_credentials::CredentialSource;

use super::decode::DecodeError;
use super::decode_executed_batch_input;
use super::input::{ExecutedBatchInputCall, ExecutedBatchInputInput};
use super::parse::{BodyRejection, ParsedBatchInput, parse_batch_input};
use super::provider::{
    FilesApiProbe, executed_provider_for, executed_provider_of, resolve_executed_provider,
    upstream_of,
};
use super::result::{ExecutedBatchInputResult, UpstreamValue};
use super::row::{RowFailure, batch_error, proxy_exception_status, row_error};
use super::transition::{BatchStatusLoader, StopWatch, resolve_transition, runner_lost};

// The class name a scripted row failure reports; the runner supplies its own router error class instead
const SCRIPTED_FAILURE_TYPE: &str = "RowFailureError";

#[derive(Debug, Error)]
pub enum ExecutedBatchInputError<SourceError>
where
    SourceError: Error + 'static,
{
    #[error("the credential source failed to resolve model `{model}`")]
    Credentials {
        model: String,
        #[source]
        source: SourceError,
    },
    #[error(transparent)]
    Limit(#[from] ApiLimitError),
}

// The dependencies one executed-batch call reads besides its input record
pub struct ExecutedBatchInput<'source, Source>
where
    Source: CredentialSource,
{
    pub credentials: &'source Source,
    pub probe: &'source dyn FilesApiProbe,
    pub resolution: &'source ResolutionContext<'source>,
    pub grants: &'source dyn ModelGrantLookup,
    pub metadata: &'source dyn FormMetadataExtractor,
    pub allowed_hosts: &'source [AllowedDestination],
    pub max_fallbacks: i64,
    pub limits: ApiLimits,
}

impl<Source> ExecutedBatchInput<'_, Source>
where
    Source: CredentialSource + Sync,
{
    #[expect(clippy::too_many_lines, reason = "one arm per owned batch callable")]
    pub async fn run(
        &self,
        input: &ExecutedBatchInputInput,
    ) -> Result<ExecutedBatchInputResult, ExecutedBatchInputError<Source::Error>> {
        match &input.call {
            ExecutedBatchInputCall::Provider { credentials } => {
                Ok(ExecutedBatchInputResult::Provider {
                    provider: executed_provider_of(credentials, self.resolution).map(str::to_owned),
                })
            }
            ExecutedBatchInputCall::Upstream {
                credentials,
                provider,
            } => Ok(ExecutedBatchInputResult::Upstream {
                upstream: upstream_of(credentials, provider, self.resolution).map(|resolved| {
                    UpstreamValue {
                        api_base: resolved.api_base,
                        api_key: resolved
                            .api_key
                            .as_ref()
                            .map(|key| key.expose_secret().to_owned()),
                    }
                }),
            }),
            ExecutedBatchInputCall::ProviderFor { credentials } => {
                Ok(ExecutedBatchInputResult::ProviderFor {
                    provider: executed_provider_for(credentials, self.probe, self.resolution)
                        .await
                        .map(str::to_owned),
                })
            }
            ExecutedBatchInputCall::ResolveProvider { model, team_id } => {
                let provider = resolve_executed_provider(
                    self.credentials,
                    model,
                    team_id.as_deref(),
                    self.probe,
                    self.resolution,
                )
                .await
                .map_err(|source| ExecutedBatchInputError::Credentials {
                    model: model.clone(),
                    source,
                })?;
                Ok(ExecutedBatchInputResult::ResolveProvider {
                    provider: provider.map(str::to_owned),
                })
            }
            ExecutedBatchInputCall::Decode { raw } => {
                match decode_executed_batch_input(raw.as_bytes(), &self.limits) {
                    Ok(line) => Ok(ExecutedBatchInputResult::Decoded { line }),
                    Err(DecodeError::Limit(error)) => Err(ExecutedBatchInputError::Limit(error)),
                    Err(DecodeError::Invalid { .. }) => Ok(ExecutedBatchInputResult::DecodeRefused),
                }
            }
            ExecutedBatchInputCall::Parse {
                content,
                endpoint,
                model,
                allow_client_side_credentials,
            } => {
                let safety = ConfiguredBodySafety {
                    model,
                    allow_client_side_credentials: *allow_client_side_credentials,
                    allowed_hosts: self.allowed_hosts,
                    grants: self.grants,
                    metadata: self.metadata,
                    max_fallbacks: self.max_fallbacks,
                };
                match parse_batch_input(content.as_bytes(), *endpoint, &safety, &self.limits)? {
                    ParsedBatchInput::Lines(lines) => {
                        Ok(ExecutedBatchInputResult::ParseLines { lines })
                    }
                    ParsedBatchInput::Invalid(invalid) => {
                        Ok(ExecutedBatchInputResult::ParseInvalid {
                            line_number: invalid.line_number,
                        })
                    }
                }
            }
            ExecutedBatchInputCall::Transition {
                current_status,
                requested,
            } => Ok(ExecutedBatchInputResult::Transition {
                status: resolve_transition(current_status, *requested),
            }),
            ExecutedBatchInputCall::RunnerLost {
                status,
                updated_at,
                now,
            } => Ok(ExecutedBatchInputResult::RunnerLost {
                lost: runner_lost(status, *updated_at, *now),
            }),
            ExecutedBatchInputCall::StopWatch {
                interval_seconds,
                statuses,
                ticks,
            } => {
                let loader = StatusCursor {
                    statuses,
                    position: AtomicUsize::new(0),
                };
                let mut watch = StopWatch::new(*interval_seconds);
                let mut stopped = Vec::new();
                for tick in ticks {
                    stopped.push(watch.stopped(*tick, &loader).await);
                }
                Ok(ExecutedBatchInputResult::StopWatch {
                    stopped,
                    loads: loader.position.load(Ordering::SeqCst),
                })
            }
            ExecutedBatchInputCall::BatchError {
                status_code,
                message,
            } => {
                let exception = batch_error(*status_code, message);
                Ok(ExecutedBatchInputResult::BatchError {
                    status: proxy_exception_status(&exception),
                    error_type: exception.error_type.clone(),
                    param: exception.param.clone(),
                    code: exception.code.clone(),
                })
            }
            ExecutedBatchInputCall::RowError {
                status_code,
                message,
            } => {
                let error = row_error(&RowFailure {
                    status_code: *status_code,
                    error_type: SCRIPTED_FAILURE_TYPE.to_owned(),
                    message: message.clone(),
                });
                Ok(ExecutedBatchInputResult::RowError {
                    status_code: error.status_code,
                    body: error.body,
                })
            }
        }
    }
}

struct StatusCursor<'statuses> {
    statuses: &'statuses [Option<String>],
    position: AtomicUsize,
}

#[async_trait]
impl BatchStatusLoader for StatusCursor<'_> {
    async fn load_status(&self) -> Option<String> {
        let index = self.position.fetch_add(1, Ordering::SeqCst);
        self.statuses.get(index).cloned().flatten()
    }
}

// The runner's reject_body: is_request_body_safe with the deployment's resolved settings
struct ConfiguredBodySafety<'scan> {
    model: &'scan str,
    allow_client_side_credentials: bool,
    allowed_hosts: &'scan [AllowedDestination],
    grants: &'scan dyn ModelGrantLookup,
    metadata: &'scan dyn FormMetadataExtractor,
    max_fallbacks: i64,
}

impl BodyRejection for ConfiguredBodySafety<'_> {
    fn reject(&self, body: &JsonObject) -> Option<String> {
        is_request_body_safe(&RequestBodySafety {
            body,
            model: self.model,
            allow_client_side_credentials: self.allow_client_side_credentials,
            allowed_hosts: self.allowed_hosts,
            grants: self.grants,
            metadata: self.metadata,
            max_fallbacks: self.max_fallbacks,
        })
        .err()
        .map(|error| error.to_string())
    }
}
