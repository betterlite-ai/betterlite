use secrecy::SecretString;
use serde::Deserialize;
use serde::de::Deserializer;

use crate::aws::request_signing::AwsOptionalParams;

#[derive(Default, Deserialize)]
#[serde(default)]
struct OptionalParamsFields {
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

impl<'de> Deserialize<'de> for AwsOptionalParams {
    fn deserialize<DeserializerType>(
        deserializer: DeserializerType,
    ) -> Result<Self, DeserializerType::Error>
    where
        DeserializerType: Deserializer<'de>,
    {
        let fields = OptionalParamsFields::deserialize(deserializer)?;
        Ok(Self {
            aws_role_name: fields.aws_role_name,
            aws_session_name: fields.aws_session_name,
            aws_region_name: fields.aws_region_name,
            aws_external_id: fields.aws_external_id,
            aws_profile_name: fields.aws_profile_name,
            aws_web_identity_token: fields.aws_web_identity_token,
            aws_sts_endpoint: fields.aws_sts_endpoint,
            aws_access_key_id: fields.aws_access_key_id,
            aws_secret_access_key: fields.aws_secret_access_key,
            aws_session_token: fields.aws_session_token,
            aws_bedrock_runtime_endpoint: fields.aws_bedrock_runtime_endpoint,
        })
    }
}
