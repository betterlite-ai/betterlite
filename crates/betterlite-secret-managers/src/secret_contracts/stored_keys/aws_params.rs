use secrecy::SecretString;
use serde::Deserialize;

use crate::aws::request_signing::AwsOptionalParams;

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct AwsStoredParams {
    aws_role_name: Option<String>,
    aws_session_name: Option<String>,
    aws_region_name: Option<String>,
    aws_external_id: Option<String>,
    aws_profile_name: Option<String>,
    aws_web_identity_token: Option<SecretString>,
    aws_sts_endpoint: Option<String>,
    aws_access_key_id: Option<SecretString>,
    aws_secret_access_key: Option<SecretString>,
    aws_session_token: Option<SecretString>,
    aws_bedrock_runtime_endpoint: Option<String>,
}

impl From<AwsStoredParams> for AwsOptionalParams {
    fn from(params: AwsStoredParams) -> Self {
        Self {
            aws_role_name: params.aws_role_name,
            aws_session_name: params.aws_session_name,
            aws_region_name: params.aws_region_name,
            aws_external_id: params.aws_external_id,
            aws_profile_name: params.aws_profile_name,
            aws_web_identity_token: params.aws_web_identity_token,
            aws_sts_endpoint: params.aws_sts_endpoint,
            aws_access_key_id: params.aws_access_key_id,
            aws_secret_access_key: params.aws_secret_access_key,
            aws_session_token: params.aws_session_token,
            aws_bedrock_runtime_endpoint: params.aws_bedrock_runtime_endpoint,
        }
    }
}
