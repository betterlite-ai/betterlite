use std::future::Future;

use betterlite_openai::chat_choices::endpoint::validate_environment as openai_headers;
use betterlite_openai::openai_base_config::Headers;
use indexmap::IndexMap;
use secrecy::SecretString;
use thiserror::Error;

use super::Surface;
use super::urls::{UrlError, region_from_path};
use crate::aws_settings::bedrock_bearer_token;
use crate::credentials::CredentialSource;
use crate::error::BedrockError;
use crate::invoke_primitives::signing::{SignRequest, sign_request as aws_sign};
use crate::request_policy::{BedrockRequestPolicy, Params, merge_invoke_headers};
use crate::signing::error::SigningError;
use crate::signing::request::AwsSignedRequest;

#[derive(Debug, Error)]
pub enum AuthError {
    #[error(transparent)]
    Region(#[from] UrlError),
    #[error(transparent)]
    Signing(#[from] SigningError),
    #[error(transparent)]
    Metadata(#[from] BedrockError),
}

pub struct HeaderInput<'call> {
    pub headers: &'call IndexMap<String, String>,
    pub api_key: Option<&'call SecretString>,
    pub configured_bearer: Option<&'call SecretString>,
    pub policy: Option<&'call BedrockRequestPolicy>,
    pub litellm_params: &'call Params,
}

pub fn validate_environment(
    surface: Surface,
    input: &HeaderInput<'_>,
) -> Result<IndexMap<String, String>, AuthError> {
    match surface {
        Surface::Invoke => Ok(merge_invoke_headers(
            input.headers,
            &[],
            input.policy.filter(|policy| !policy.fields.is_empty()),
            input.litellm_params,
        )?),
        Surface::Runtime => {
            let bearer = bedrock_bearer_token(input.api_key, input.configured_bearer);
            let caller: Headers = input
                .headers
                .iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect();
            Ok(openai_headers(bearer.as_ref(), &caller)
                .into_iter()
                .collect())
        }
    }
}

pub trait Signer: Send + Sync {
    fn sign(
        &self,
        request: SignRequest<'_>,
    ) -> impl Future<Output = Result<AwsSignedRequest, SigningError>> + Send;
}

pub struct AwsSigner<Source> {
    pub credentials: Source,
}

impl<Source: CredentialSource> Signer for AwsSigner<Source> {
    async fn sign(&self, request: SignRequest<'_>) -> Result<AwsSignedRequest, SigningError> {
        aws_sign(request, |settings, region| {
            self.credentials
                .resolve(settings.clone(), region.to_owned())
        })
        .await
    }
}

pub async fn sign_request<S>(
    surface: Surface,
    request: SignRequest<'_>,
    signer: &S,
) -> Result<AwsSignedRequest, AuthError>
where
    S: Signer,
{
    let options = match surface {
        Surface::Invoke => request.optional_params.clone(),
        Surface::Runtime => {
            region_from_path(request.optional_params, request.model.unwrap_or_default())?
        }
    };
    let signing = SignRequest {
        optional_params: &options,
        ..request
    };
    Ok(signer.sign(signing).await?)
}
