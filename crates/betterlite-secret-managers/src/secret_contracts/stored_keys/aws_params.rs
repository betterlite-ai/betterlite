use secrecy::SecretString;
use serde::Deserialize;

use crate::aws::request_signing::AwsOptionalParams;

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct AwsStoredParams {
    #[serde(rename = "aws_role_name")]
    role_name: Option<String>,
    #[serde(rename = "aws_session_name")]
    session_name: Option<String>,
    #[serde(rename = "aws_region_name")]
    region_name: Option<String>,
    #[serde(rename = "aws_external_id")]
    external_id: Option<String>,
    #[serde(rename = "aws_profile_name")]
    profile_name: Option<String>,
    #[serde(rename = "aws_web_identity_token")]
    web_identity_token: Option<SecretString>,
    #[serde(rename = "aws_sts_endpoint")]
    sts_endpoint: Option<String>,
    #[serde(rename = "aws_access_key_id")]
    access_key_id: Option<SecretString>,
    #[serde(rename = "aws_secret_access_key")]
    secret_access_key: Option<SecretString>,
    #[serde(rename = "aws_session_token")]
    session_token: Option<SecretString>,
    #[serde(rename = "aws_bedrock_runtime_endpoint")]
    bedrock_runtime_endpoint: Option<String>,
}

impl From<AwsStoredParams> for AwsOptionalParams {
    fn from(params: AwsStoredParams) -> Self {
        Self {
            aws_role_name: params.role_name,
            aws_session_name: params.session_name,
            aws_region_name: params.region_name,
            aws_external_id: params.external_id,
            aws_profile_name: params.profile_name,
            aws_web_identity_token: params.web_identity_token,
            aws_sts_endpoint: params.sts_endpoint,
            aws_access_key_id: params.access_key_id,
            aws_secret_access_key: params.secret_access_key,
            aws_session_token: params.session_token,
            aws_bedrock_runtime_endpoint: params.bedrock_runtime_endpoint,
        }
    }
}
