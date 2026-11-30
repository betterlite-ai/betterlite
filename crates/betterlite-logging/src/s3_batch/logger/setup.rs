use crate::aws_credentials::{BoundCredentials, CredentialRequest};
use crate::s3_batch::logger::{InitError, S3BatchDeps};
use crate::s3_batch::upload_bounded::UploadLimiter;
use crate::s3_transport::transport::{S3Transport, ThrottleSink};
use crate::s3_transport::url_construction::{EndpointInputs, resolve_endpoint};
use crate::s3_v2::connection::Credentials as ConnectionCredentials;
use crate::s3_v2::{Feature, S3Parameters};
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use std::sync::Arc;
use std::time::Duration;
const BATCH_SIZE_VARIABLE: &str = "DEFAULT_S3_BATCH_SIZE";
const FLUSH_VARIABLE: &str = "DEFAULT_S3_FLUSH_INTERVAL_SECONDS";
const DEFAULT_BATCH_SIZE: usize = 512;
const DEFAULT_FLUSH_INTERVAL_SECONDS: usize = 10;
#[derive(Debug)]
struct LimiterSink {
    limiter: Arc<UploadLimiter>,
    observer: Option<Arc<dyn ThrottleSink>>,
}
impl ThrottleSink for LimiterSink {
    fn record(&self, throttled: bool) {
        self.limiter.record(throttled);
        if let Some(observer) = &self.observer {
            observer.record(throttled);
        }
    }
}
// the s3_aws_* values and s3_region_name, as S3Logger v2 hands them to get_credentials for each signed PUT
fn aws_settings(credentials: &ConnectionCredentials, region: Option<String>) -> AwsSettings {
    AwsSettings {
        access_key_id: credentials.aws_access_key_id.clone(),
        secret_access_key: credentials.aws_secret_access_key.clone(),
        session_token: credentials.aws_session_token.clone(),
        region_name: region,
        session_name: credentials.aws_session_name.clone(),
        profile_name: credentials.aws_profile_name.clone(),
        role_name: credentials.aws_role_name.clone(),
        web_identity_token: credentials.aws_web_identity_token.clone(),
        sts_endpoint: credentials.aws_sts_endpoint.clone(),
        external_id: None,
        session_tags: None,
        role_arn: None,
        web_identity_token_file: None,
        bearer_token: None,
    }
}

pub(super) fn schedule(environment: &dyn EnvironmentLookup) -> (usize, Duration) {
    let batch_size = positive_setting(environment, BATCH_SIZE_VARIABLE, DEFAULT_BATCH_SIZE);
    let seconds = positive_setting(environment, FLUSH_VARIABLE, DEFAULT_FLUSH_INTERVAL_SECONDS);
    (
        batch_size,
        Duration::from_secs(u64::try_from(seconds).unwrap_or(10)),
    )
}
fn positive_setting(
    environment: &dyn EnvironmentLookup,
    setting: &'static str,
    fallback: usize,
) -> usize {
    let Some(text) = environment.lookup(setting) else {
        return fallback;
    };
    match text.trim().parse::<usize>() {
        Ok(value) if value > 0 => value,
        _ => {
            tracing::warn!(setting, value = %text, fallback, "s3 logging: setting is not a positive integer");
            fallback
        }
    }
}
pub(super) fn transport(
    parameters: &S3Parameters<()>,
    deps: &S3BatchDeps,
) -> Result<(S3Transport, Arc<UploadLimiter>), InitError> {
    let adaptive = parameters.features.contains(&Feature::AdaptiveConcurrency);
    let uploads = Arc::new(UploadLimiter::new(
        parameters.max_concurrent_uploads,
        adaptive.then_some(
            parameters
                .max_adaptive_concurrency
                .max(parameters.max_concurrent_uploads),
        ),
    )?);
    let throttle = adaptive.then(|| -> Arc<dyn ThrottleSink> {
        Arc::new(LimiterSink {
            limiter: Arc::clone(&uploads),
            observer: deps.throttle_observer.clone(),
        })
    });
    let transport = S3Transport {
        client: Arc::clone(&deps.client),
        endpoint: resolve_endpoint(
            EndpointInputs {
                bucket: parameters.connection.bucket_name.as_deref(),
                region: parameters.connection.region_name.as_deref(),
                endpoint_url: parameters.connection.endpoint_url.as_deref(),
                virtual_hosted_style: parameters.features.contains(&Feature::VirtualHostedStyle),
            },
            deps.environment.as_ref(),
        )?,
        credentials: Arc::new(BoundCredentials {
            aws: Arc::clone(&deps.aws),
            request: CredentialRequest::GetCredentials(Box::new(aws_settings(
                &parameters.connection.credentials,
                parameters.connection.region_name.clone(),
            ))),
        }),
        encryption: parameters.encryption.clone(),
        drop_on_terminal_error: parameters.features.contains(&Feature::DropOnTerminalError),
        throttle,
        clock: Arc::clone(&deps.clock),
    };
    Ok((transport, uploads))
}
