use async_trait::async_trait;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_config::tls::TlsPolicy;
use betterlite_core::rag::ingestion::ocr::OcrOperation;
use betterlite_http::proxy::pool::{ClientPool, PoolError};
use betterlite_http::user_url::fetch::UserUrlFetcher;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_ocr::json::{Json, Object};
use betterlite_ocr::ocr_auth::{
    AwsRequestSigner, AwsSigningRequest, AzureTokenSource, VertexAccessToken, VertexTokenSource,
};
use betterlite_ocr::ocr_config::PreparedOcrRequest;
use betterlite_ocr::ocr_config::connection::OcrSourced;
use betterlite_ocr::ocr_error::{OcrAuthError, OcrError, OcrSecretError};
use betterlite_ocr::ocr_http::{OcrClient, SecretSource};
use betterlite_ocr::ocr_settings::OcrSettings;
use betterlite_rag::rag_step_ports::ocr::{NativeOcr, OcrCall};
use betterlite_sigv4::credentials::Credentials;
use betterlite_sigv4::sign::{Signable, SigningMode, sign_request};
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::SystemTime;
// One client per call, built from the session's environment: the secrets LiteLLM would read from os.environ.
#[must_use]
#[cfg_attr(test, mutants::skip)]
pub(crate) fn ocr_port(
    pool: &ClientPool,
    tls: &TlsPolicy,
    proxy: &Arc<ProxyPolicy>,
    environment: &BTreeMap<String, String>,
    aws: &AwsCredentialChain,
) -> Result<Arc<dyn OcrOperation>, PoolError> {
    let template = build(pool, tls, proxy, environment, aws)?;
    let factory = move || OcrClient {
        provider_http: template.provider_http.clone(),
        polling_http: template.polling_http.clone(),
        document_http: template.document_http.clone(),
        document_fetcher: template.document_fetcher.clone(),
        settings: template.settings.clone(),
        secrets: Arc::clone(&template.secrets),
        azure: Arc::clone(&template.azure),
        aws: Arc::clone(&template.aws),
        vertex: Arc::clone(&template.vertex),
    };
    Ok(Arc::new(OcrCall {
        backend: NativeOcr { client: factory },
    }))
}
#[cfg_attr(test, mutants::skip)]
fn build(
    pool: &ClientPool,
    tls: &TlsPolicy,
    proxy: &Arc<ProxyPolicy>,
    environment: &BTreeMap<String, String>,
    aws: &AwsCredentialChain,
) -> Result<OcrClient, PoolError> {
    let client = pool.client(tls, proxy)?;
    Ok(OcrClient {
        provider_http: client.clone(),
        polling_http: client.clone(),
        document_http: client,
        document_fetcher: UserUrlFetcher {
            validator: UrlValidator::new(SystemResolver, &[], &tls.verification),
            validation: true,
        },
        settings: OcrSettings::from_environment(environment),
        secrets: Arc::new(EnvironmentSecrets {
            environment: environment.clone(),
        }),
        azure: Arc::new(NoAzureToken),
        aws: Arc::new(ChainSigner { aws: aws.clone() }),
        vertex: Arc::new(NoVertexToken),
    })
}
// get_secret_str: the environment value, with an empty one counting as unset
struct EnvironmentSecrets {
    environment: BTreeMap<String, String>,
}
impl SecretSource for EnvironmentSecrets {
    #[cfg_attr(test, mutants::skip)]
    fn secret(&self, name: &str) -> Result<Option<SecretString>, OcrSecretError> {
        Ok(self
            .environment
            .get(name)
            .filter(|value| !value.is_empty())
            .map(|value| SecretString::from(value.clone())))
    }
}
// Entra ID needs azure-identity, which betterlite does not port, so a caller token is the only Azure credential.
struct NoAzureToken;
#[async_trait]
impl AzureTokenSource for NoAzureToken {
    #[cfg_attr(test, mutants::skip)]
    async fn token(
        &self,
        _request: &PreparedOcrRequest,
    ) -> Result<Option<OcrSourced<SecretString>>, OcrError> {
        Ok(None)
    }
}
// litellm-rust's SigV4Signer over the session's chain: Textract resolved the region and service before signing
struct ChainSigner {
    aws: AwsCredentialChain,
}
#[async_trait]
impl AwsRequestSigner for ChainSigner {
    #[cfg_attr(test, mutants::skip)]
    async fn sign(
        &self,
        request: &AwsSigningRequest<'_>,
    ) -> Result<Vec<(String, String)>, OcrError> {
        let settings = aws_settings(request.optional_params)?;
        let credentials = match host_supplied_credentials(&settings) {
            Some(credentials) => credentials,
            None => self
                .aws
                .get_credentials(&settings, None)
                .await
                .map_err(|source| {
                    OcrError::Auth(OcrAuthError::InvalidConfiguration {
                        detail: source.to_string(),
                    })
                })?,
        };
        sign_request(&Signable {
            method: request.method,
            url: request.url,
            headers: request.headers,
            body: request.body,
            service: request.service,
            region: request.region,
            credentials: &credentials,
            mode: SigningMode::SigV4Auth,
            now: SystemTime::now(),
        })
        .map_err(|source| {
            OcrError::Auth(OcrAuthError::InvalidConfiguration {
                detail: source.to_string(),
            })
        })
    }
}
// aws_auth_config: every aws_* text the caller passed, with the matching AWS_* name filled in by the chain
#[cfg_attr(test, mutants::skip)]
fn aws_settings(params: &Object) -> Result<AwsSettings, OcrError> {
    Ok(AwsSettings {
        access_key_id: text_param(params, "aws_access_key_id")?.map(SecretString::from),
        secret_access_key: text_param(params, "aws_secret_access_key")?.map(SecretString::from),
        session_token: text_param(params, "aws_session_token")?.map(SecretString::from),
        region_name: text_param(params, "aws_region_name")?,
        session_name: text_param(params, "aws_session_name")?,
        profile_name: text_param(params, "aws_profile_name")?,
        role_name: text_param(params, "aws_role_name")?,
        web_identity_token: text_param(params, "aws_web_identity_token")?.map(SecretString::from),
        sts_endpoint: text_param(params, "aws_sts_endpoint")?,
        external_id: text_param(params, "aws_external_id")?,
        session_tags: None,
        role_arn: None,
        web_identity_token_file: None,
        bearer_token: None,
    })
}
#[cfg_attr(test, mutants::skip)]
fn text_param(params: &Object, name: &str) -> Result<Option<String>, OcrError> {
    match params.get(name) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(text)) => Ok(Some(text.clone())),
        Some(_) => Err(OcrError::RequestField {
            path: name.to_owned(),
        }),
    }
}
// from_params: a host's own key pair signs as given, before any role or profile the environment names
#[cfg_attr(test, mutants::skip)]
fn host_supplied_credentials(settings: &AwsSettings) -> Option<Credentials> {
    Some(Credentials {
        access_key_id: text_credential(settings.access_key_id.as_ref())?,
        secret_access_key: text_credential(settings.secret_access_key.as_ref())?,
        session_token: text_credential(settings.session_token.as_ref()),
    })
}
// from_params trims every host-supplied value and reads an empty one as unset
#[cfg_attr(test, mutants::skip)]
fn text_credential(value: Option<&SecretString>) -> Option<SecretString> {
    let text = value?.expose_secret().trim();
    if text.is_empty() {
        return None;
    }
    Some(SecretString::from(text.to_owned()))
}
// A Vertex access token needs google-auth; without it the provider answers its own auth failure.
struct NoVertexToken;
#[async_trait]
impl VertexTokenSource for NoVertexToken {
    #[cfg_attr(test, mutants::skip)]
    async fn token(&self, _request: &PreparedOcrRequest) -> Result<VertexAccessToken, OcrError> {
        Err(OcrError::Unsupported("vertex access tokens"))
    }
}
