use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    model_list: Vec<RawDeployment>,
}

#[derive(Debug, Default, Deserialize)]
struct RawDeployment {
    #[serde(default)]
    litellm_params: RawParams,
}

#[derive(Debug, Default, Deserialize)]
struct RawParams {
    #[serde(rename = "aws_access_key_id")]
    access_key_id: Option<SecretString>,
    #[serde(rename = "aws_secret_access_key")]
    secret_access_key: Option<SecretString>,
    #[serde(rename = "aws_session_token")]
    session_token: Option<SecretString>,
    #[serde(rename = "aws_region_name")]
    region_name: Option<String>,
    aws_bedrock_runtime_endpoint: Option<String>,
    #[serde(rename = "aws_session_name")]
    session_name: Option<String>,
    #[serde(rename = "aws_profile_name")]
    profile_name: Option<String>,
    #[serde(rename = "aws_role_name")]
    role_name: Option<String>,
    #[serde(rename = "aws_web_identity_token")]
    web_identity_token: Option<SecretString>,
    #[serde(rename = "aws_sts_endpoint")]
    sts_endpoint: Option<String>,
    #[serde(rename = "aws_external_id")]
    external_id: Option<String>,
    #[serde(rename = "aws_session_tags")]
    session_tags: Option<SessionTagValue>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum SessionTagValue {
    Null,
    Boolean(bool),
    Integer(i64),
    Unsigned(u64),
    Float(f64),
    Text(String),
    List(Vec<Self>),
    Mapping(IndexMap<String, Self>),
}

#[derive(Debug, Clone, Default)]
pub struct AwsSettings {
    pub access_key_id: Option<SecretString>,
    pub secret_access_key: Option<SecretString>,
    pub session_token: Option<SecretString>,
    pub region_name: Option<String>,
    pub session_name: Option<String>,
    pub profile_name: Option<String>,
    pub role_name: Option<String>,
    pub web_identity_token: Option<SecretString>,
    pub sts_endpoint: Option<String>,
    pub external_id: Option<String>,
    pub session_tags: Option<SessionTagValue>,
    pub role_arn: Option<String>,
    pub web_identity_token_file: Option<String>,
    pub bearer_token: Option<SecretString>,
}

impl AwsSettings {
    #[must_use]
    pub fn with_environment<L>(self, lookup: &L) -> Self
    where
        L: EnvironmentLookup,
    {
        Self {
            access_key_id: self
                .access_key_id
                .or_else(|| lookup.lookup("AWS_ACCESS_KEY_ID").map(SecretString::from)),
            secret_access_key: self.secret_access_key.or_else(|| {
                lookup
                    .lookup("AWS_SECRET_ACCESS_KEY")
                    .map(SecretString::from)
            }),
            session_token: self
                .session_token
                .or_else(|| lookup.lookup("AWS_SESSION_TOKEN").map(SecretString::from)),
            region_name: self
                .region_name
                .or_else(|| lookup.lookup("AWS_REGION_NAME")),
            session_name: self
                .session_name
                .or_else(|| lookup.lookup("AWS_SESSION_NAME")),
            profile_name: self
                .profile_name
                .or_else(|| lookup.lookup("AWS_PROFILE_NAME")),
            role_name: self.role_name.or_else(|| lookup.lookup("AWS_ROLE_NAME")),
            web_identity_token: self.web_identity_token.or_else(|| {
                lookup
                    .lookup("AWS_WEB_IDENTITY_TOKEN")
                    .map(SecretString::from)
            }),
            sts_endpoint: self
                .sts_endpoint
                .or_else(|| lookup.lookup("AWS_STS_ENDPOINT")),
            external_id: self
                .external_id
                .or_else(|| lookup.lookup("AWS_EXTERNAL_ID")),
            session_tags: self.session_tags,
            role_arn: self.role_arn,
            web_identity_token_file: self.web_identity_token_file,
            bearer_token: self.bearer_token,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub deployments: Vec<AwsSettings>,
    pub embedding_targets: Vec<EmbeddingTarget>,
}

// Embeddings rank AWS_REGION ahead of AWS_REGION_NAME, even when the latter matches an explicit region.
#[derive(Debug, Clone, Default)]
pub struct EmbeddingTarget {
    pub region: Option<String>,
    pub endpoint: Option<String>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let mut deployments = Vec::with_capacity(self.model_list.len());
        let mut embedding_targets = Vec::with_capacity(self.model_list.len());
        for (index, deployment) in self.model_list.into_iter().enumerate() {
            let (settings, target) = snapshot(deployment.litellm_params, index, lookup)?;
            deployments.push(settings);
            embedding_targets.push(target);
        }
        Ok(Settings {
            deployments,
            embedding_targets,
        })
    }
}

struct Resolver<'lookup, L> {
    index: usize,
    lookup: &'lookup L,
}

impl<L> Resolver<'_, L>
where
    L: EnvironmentLookup,
{
    fn value<T>(&self, value: Option<String>, key: &str) -> Result<Option<T>, ConfigError>
    where
        T: From<String>,
    {
        let path = format!("model_list.{}.litellm_params.{key}", self.index);
        value
            .map(|text| resolve_string(text, &path, self.lookup).map(T::from))
            .transpose()
    }

    fn secret(
        &self,
        value: Option<SecretString>,
        key: &str,
    ) -> Result<Option<SecretString>, ConfigError> {
        let path = format!("model_list.{}.litellm_params.{key}", self.index);
        value
            .map(|secret| {
                resolve_string(secret.expose_secret().to_owned(), &path, self.lookup)
                    .map(SecretString::from)
            })
            .transpose()
    }
}

type Snapshot = (AwsSettings, EmbeddingTarget);
fn snapshot<L>(raw: RawParams, index: usize, lookup: &L) -> Result<Snapshot, ConfigError>
where
    L: EnvironmentLookup,
{
    let resolver = Resolver { index, lookup };
    let configured = AwsSettings {
        access_key_id: resolver.secret(raw.access_key_id, "aws_access_key_id")?,
        secret_access_key: resolver.secret(raw.secret_access_key, "aws_secret_access_key")?,
        session_token: resolver.secret(raw.session_token, "aws_session_token")?,
        region_name: resolver.value(raw.region_name, "aws_region_name")?,
        session_name: resolver.value(raw.session_name, "aws_session_name")?,
        profile_name: resolver.value(raw.profile_name, "aws_profile_name")?,
        role_name: resolver.value(raw.role_name, "aws_role_name")?,
        web_identity_token: resolver.secret(raw.web_identity_token, "aws_web_identity_token")?,
        sts_endpoint: resolver.value(raw.sts_endpoint, "aws_sts_endpoint")?,
        external_id: resolver.value(raw.external_id, "aws_external_id")?,
        session_tags: raw.session_tags,
        role_arn: lookup.lookup("AWS_ROLE_ARN"),
        web_identity_token_file: lookup.lookup("AWS_WEB_IDENTITY_TOKEN_FILE"),
        bearer_token: lookup
            .lookup("AWS_BEARER_TOKEN_BEDROCK")
            .map(SecretString::from),
    };
    let endpoint = raw.aws_bedrock_runtime_endpoint;
    let target = EmbeddingTarget {
        region: configured.region_name.clone(),
        endpoint: resolver.value(endpoint, "aws_bedrock_runtime_endpoint")?,
    };
    Ok((configured.with_environment(lookup), target))
}

mod tests;
