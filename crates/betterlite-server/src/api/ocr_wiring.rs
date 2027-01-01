pub(crate) mod azure;
mod tests;

use std::collections::BTreeMap;
use std::error::Error;
use std::str::from_utf8;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_bedrock::signing::json_post::{JsonPost, sign_aws_json_post};
use betterlite_config::sections::Section as _;
use betterlite_config::sections::bedrock_settings::{AwsSettings, Raw};
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::tls::Verification;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_http::user_url::fetch::UserUrlFetcher;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_models::model_registration::JsonObject;
use betterlite_ocr::ocr_auth::{
    AwsRequestSigner, AwsSigningRequest, VertexAccessToken, VertexTokenSource,
};
use betterlite_ocr::ocr_config::{PreparedOcrRequest, Secrets};
use betterlite_ocr::ocr_error::{OcrAuthError, OcrError, OcrSecretError};
use betterlite_ocr::ocr_http::{OcrClient, SecretSource};
use betterlite_ocr::ocr_provider::OcrConfigKind;
use betterlite_ocr::ocr_settings::OcrSettings;
use betterlite_vertex::token_cache::CredentialCache;
use secrecy::{ExposeSecret as _, SecretString};

use self::azure::Azure;
use crate::server::chat_setup::vertex_embedding::vertex_credential_cache;
use crate::state::ServerState;

pub(crate) async fn client(
    server: &Arc<ServerState>,
    slot: Option<usize>,
    kind: OcrConfigKind,
) -> Result<OcrClient, OcrError> {
    let shared = &server.shared;
    let sections = &server.config.sections;
    let policy = &sections.user_url_policy;
    let (settings, vertex) = vertex_settings(server, slot)?;
    let aws = slot
        .and_then(|index| sections.bedrock_settings.deployments.get(index))
        .cloned()
        .unwrap_or_default();
    let secrets = ProviderSecrets::read(server, kind).await?;
    Ok(OcrClient {
        provider_http: shared.client.clone(),
        polling_http: shared.client.clone(),
        document_http: shared.http.clone(),
        document_fetcher: UserUrlFetcher {
            validator: UrlValidator::new(
                SystemResolver,
                &policy.user_url_allowed_hosts,
                &Verification::Enabled,
            ),
            validation: policy.user_url_validation,
        },
        settings,
        secrets: Arc::new(secrets),
        azure: Arc::new(Azure {
            server: Arc::clone(server),
            slot,
        }),
        aws: Arc::new(Signer {
            server: Arc::clone(server),
            settings: aws,
        }),
        vertex: Arc::new(vertex),
    })
}

fn vertex_settings(
    server: &ServerState,
    slot: Option<usize>,
) -> Result<(OcrSettings, Vertex), OcrError> {
    let sections = &server.config.sections;
    let defaults = &sections.vertex_credential_sources;
    let row = slot.and_then(|index| server.executor.deployments.get(index));
    let mut settings = OcrSettings::from_environment(&server.shared.environment);
    settings.enable_azure_ad_token_refresh =
        sections.azure_credentials.enable_azure_ad_token_refresh;
    settings.vertex_project = row
        .and_then(|item| item.vertex_project.clone())
        .or_else(|| defaults.project.clone());
    settings.vertex_location = row
        .and_then(|item| item.vertex_location.clone())
        .or_else(|| defaults.location.clone());
    let credentials = match row.and_then(|item| item.vertex_credentials.as_ref()) {
        Some(value) => Some(
            ConfiguredCredentials::from_text(value.expose_secret().to_owned())
                .map_err(auth_failure)?,
        ),
        None => defaults.credentials.clone(),
    };
    Ok((
        settings,
        Vertex {
            cache: vertex_credential_cache(server),
            credentials,
        },
    ))
}

struct ProviderSecrets(Secrets);

impl ProviderSecrets {
    // Resolve only the provider's names on the blocking pool before the synchronous SDK reads them.
    async fn read(server: &ServerState, kind: OcrConfigKind) -> Result<Self, OcrError> {
        let mut values = Secrets::new();
        for name in kind.secret_names() {
            let secret = server
                .shared
                .live_secrets
                .secret_str(name)
                .await
                .map_err(|source| {
                    OcrError::Secret(OcrSecretError::Resolution {
                        name: name.to_owned(),
                        detail: source.to_string(),
                    })
                })?;
            if let Some(value) = secret {
                values.insert(name.to_owned(), value);
            }
        }
        Ok(Self(values))
    }
}

impl SecretSource for ProviderSecrets {
    fn secret(&self, name: &str) -> Result<Option<SecretString>, OcrSecretError> {
        Ok(self.0.get(name).cloned())
    }
}

pub(crate) fn textract_signer(
    server: &Arc<ServerState>,
    trusted: &JsonObject,
) -> Result<Arc<dyn AwsRequestSigner>, OcrError> {
    let deployment = BTreeMap::from([("litellm_params", trusted)]);
    let raw: Raw =
        transcode(&BTreeMap::from([("model_list", [deployment])])).map_err(auth_failure)?;
    let settings = raw
        .convert(&server.shared.environment)
        .map_err(auth_failure)?
        .deployments
        .pop()
        .ok_or(OcrError::Unsupported("missing Textract deployment"))?;
    Ok(Arc::new(Signer {
        server: Arc::clone(server),
        settings,
    }))
}

struct Signer {
    server: Arc<ServerState>,
    settings: AwsSettings,
}

#[async_trait]
impl AwsRequestSigner for Signer {
    async fn sign(
        &self,
        request: &AwsSigningRequest<'_>,
    ) -> Result<Vec<(String, String)>, OcrError> {
        let credentials = self
            .server
            .shared
            .aws_credentials
            .get_credentials(&self.settings, None)
            .await
            .map_err(auth_failure)?;
        let signed = sign_aws_json_post(JsonPost {
            service_name: request.service,
            region: Some(request.region),
            url: request.url,
            body: from_utf8(request.body).map_err(auth_failure)?,
            headers: request.headers,
            credentials: &credentials,
            now: SystemTime::from(self.server.virtual_key_auth.clock.now()),
        })
        .map_err(auth_failure)?;
        // The OCR transport appends the signature to the request it already has.
        Ok(signed
            .headers
            .into_iter()
            .filter(|(name, _)| {
                matches!(
                    name.to_ascii_lowercase().as_str(),
                    "authorization" | "x-amz-date" | "date" | "x-amz-security-token"
                )
            })
            .collect())
    }
}

struct Vertex {
    cache: CredentialCache,
    credentials: Option<ConfiguredCredentials>,
}

#[async_trait]
impl VertexTokenSource for Vertex {
    async fn token(&self, request: &PreparedOcrRequest) -> Result<VertexAccessToken, OcrError> {
        let project = request.connection.settings.vertex_project.as_deref();
        let access = self
            .cache
            .get_access_token(self.credentials.as_ref(), project)
            .await
            .map_err(auth_failure)?;
        Ok(VertexAccessToken {
            token: access.token,
            project: Some(access.project),
        })
    }
}

fn auth_failure<Source>(source: Source) -> OcrError
where
    Source: Error,
{
    OcrError::Auth(OcrAuthError::InvalidConfiguration {
        detail: source.to_string(),
    })
}
