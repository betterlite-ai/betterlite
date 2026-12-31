use std::collections::BTreeMap;

use secrecy::SecretString;

use super::SecretManagerClient;
use super::error::SecretDispatchError;
use super::local;
use super::settings::SecretManagerSettings;
use crate::aws_secret_reads::parse_primary_secret;

// AWSSecretsManagerV2 also reads the primary name through the bootstrap check.
const BOOTSTRAP_NAMES: [&str; 5] = [
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_REGION_NAME",
    "AWS_REGION",
    "AWS_BEDROCK_RUNTIME_ENDPOINT",
];

pub(super) async fn read(
    client: &SecretManagerClient,
    secret_name: &str,
    settings: Option<&SecretManagerSettings>,
    environment: &BTreeMap<String, String>,
) -> Result<Option<SecretString>, SecretDispatchError> {
    let SecretManagerClient::AwsSecretManager(handle) = client else {
        return Ok(None);
    };
    if BOOTSTRAP_NAMES.contains(&secret_name) {
        return Ok(local::read(environment, secret_name));
    }
    let primary = settings.and_then(|provided| provided.primary_secret_name.as_deref());
    if let Some(name) = primary.filter(|name| BOOTSTRAP_NAMES.contains(name)) {
        let text = local::read(environment, name);
        return Ok(parse_primary_secret(text.as_ref())?.remove(secret_name));
    }
    handle
        .read_secret(secret_name, primary)
        .await
        .map_err(SecretDispatchError::AwsSecretManager)
}
