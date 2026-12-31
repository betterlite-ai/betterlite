use std::collections::BTreeMap;

use secrecy::SecretString;

use super::SecretManagerClient;
use super::error::SecretDispatchError;
use super::local;
use super::settings::SecretManagerSettings;

pub(super) async fn read(
    client: &SecretManagerClient,
    secret_name: &str,
    settings: Option<&SecretManagerSettings>,
    environment: &BTreeMap<String, String>,
) -> Result<Option<SecretString>, SecretDispatchError> {
    let SecretManagerClient::AwsSecretManager(handle) = client else {
        return Ok(None);
    };
    // AWSSecretsManagerV2 bootstraps the client from these names before consulting a primary secret.
    if matches!(
        secret_name,
        "AWS_ACCESS_KEY_ID"
            | "AWS_SECRET_ACCESS_KEY"
            | "AWS_REGION_NAME"
            | "AWS_REGION"
            | "AWS_BEDROCK_RUNTIME_ENDPOINT"
    ) {
        return Ok(local::read(environment, secret_name));
    }
    let primary_secret_name = settings.and_then(|provided| provided.primary_secret_name.as_deref());
    handle
        .read_secret(secret_name, primary_secret_name)
        .await
        .map_err(SecretDispatchError::AwsSecretManager)
}
