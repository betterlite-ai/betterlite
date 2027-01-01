use betterlite_config::sections::bedrock_settings::SessionTagValue;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};
use thiserror::Error;

mod tests;

pub const AWS_REGION_NAME: &str = "AWS_REGION_NAME";
pub const AWS_REGION: &str = "AWS_REGION";
pub const AWS_BEDROCK_RUNTIME_ENDPOINT: &str = "AWS_BEDROCK_RUNTIME_ENDPOINT";
pub const AWS_BEARER_TOKEN_BEDROCK: &str = "AWS_BEARER_TOKEN_BEDROCK";
pub const BEDROCK_MANTLE_REGION: &str = "BEDROCK_MANTLE_REGION";
pub const BEDROCK_MANTLE_API_BASE: &str = "BEDROCK_MANTLE_API_BASE";
pub const BEDROCK_MANTLE_API_KEY: &str = "BEDROCK_MANTLE_API_KEY";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AwsRead {
    RegionNames,
    BearerToken,
    RuntimeEndpoint,
    MantleRegion,
    MantleApiBase,
    MantleBearer,
}

// the get_secret answers base_aws_llm.py and bedrock_mantle read per call; a name the caller did not ask for stays None
#[derive(Debug, Clone, Default)]
pub struct AwsEnvironment {
    pub region_name: Option<String>,
    pub region: Option<String>,
    pub runtime_endpoint: Option<String>,
    pub bearer_token: Option<SecretString>,
    pub mantle_region: Option<String>,
    pub mantle_api_base: Option<String>,
    pub mantle_api_key: Option<SecretString>,
    // the selected attempt's own keys, set by the caller before staging; None signs with the startup row's
    pub attempt_keys: Option<AttemptKeys>,
}

// the AWS parameters the router merged from the selected row and the caller's kwargs for one attempt, less its drop list
#[derive(Debug, Clone, Default)]
pub struct AttemptKeys {
    pub access_key_id: Option<SecretString>,
    pub secret_access_key: Option<SecretString>,
    pub session_token: Option<SecretString>,
    pub region_name: Option<String>,
    pub session_name: Option<String>,
    pub profile_name: Option<String>,
    pub role_name: Option<String>,
    pub web_identity_token: Option<SecretString>,
    pub external_id: Option<String>,
    pub session_tags: Option<SessionTagValue>,
    // the row's own endpoints, since the router removes a caller's before it merges the row
    pub sts_endpoint: Option<String>,
    pub runtime_endpoint: Option<String>,
    // the effective additional_drop_params, which also clear what the startup settings hold
    pub dropped: Vec<String>,
}

impl AwsEnvironment {
    // what the router pins on a call before the credentials stage reads anything
    #[must_use]
    pub fn for_attempt(keys: AttemptKeys) -> Self {
        Self {
            region_name: None,
            region: None,
            runtime_endpoint: None,
            bearer_token: None,
            mantle_region: None,
            mantle_api_base: None,
            mantle_api_key: None,
            attempt_keys: Some(keys),
        }
    }
}

// the message names the variable and never a value the manager or the environment answered
#[derive(Debug, Error)]
#[error("the secret {name} could not be read")]
pub struct AwsReadError {
    pub name: &'static str,
    #[source]
    pub source: SecretLookupError,
}

pub async fn read_environment(
    secrets: &LiveSecrets,
    reads: &[AwsRead],
) -> Result<AwsEnvironment, AwsReadError> {
    let mut environment = AwsEnvironment::default();
    for read in reads {
        match read {
            // both region functions read AWS_REGION_NAME and then AWS_REGION, and only the caller picks between them
            AwsRead::RegionNames => {
                environment.region_name =
                    read_text(secrets, AWS_REGION_NAME, Kept::AnyText).await?;
                environment.region = read_text(secrets, AWS_REGION, Kept::AnyText).await?;
            }
            // get_secret_str followed by `token or None`, so an empty text and a boolean are both unset
            AwsRead::BearerToken => {
                environment.bearer_token = read_secret(secrets, AWS_BEARER_TOKEN_BEDROCK).await?;
            }
            AwsRead::RuntimeEndpoint => {
                environment.runtime_endpoint =
                    read_text(secrets, AWS_BEDROCK_RUNTIME_ENDPOINT, Kept::AnyText).await?;
            }
            AwsRead::MantleRegion => read_mantle_region(secrets, &mut environment).await?,
            AwsRead::MantleApiBase => {
                environment.mantle_api_base =
                    read_text(secrets, BEDROCK_MANTLE_API_BASE, Kept::NonEmpty).await?;
            }
            AwsRead::MantleBearer => read_mantle_bearer(secrets, &mut environment).await?,
        }
    }
    Ok(environment)
}

// resolve_mantle_region's `or` chain: each name is read only while the ones before it answered nothing
async fn read_mantle_region(
    secrets: &LiveSecrets,
    environment: &mut AwsEnvironment,
) -> Result<(), AwsReadError> {
    environment.mantle_region = read_text(secrets, BEDROCK_MANTLE_REGION, Kept::NonEmpty).await?;
    if environment.mantle_region.is_some() {
        return Ok(());
    }
    environment.region_name = read_text(secrets, AWS_REGION_NAME, Kept::NonEmpty).await?;
    if environment.region_name.is_some() {
        return Ok(());
    }
    environment.region = read_text(secrets, AWS_REGION, Kept::NonEmpty).await?;
    Ok(())
}

// resolve_mantle_bearer_token: BEDROCK_MANTLE_API_KEY, then AWS_BEARER_TOKEN_BEDROCK only when that is unset
async fn read_mantle_bearer(
    secrets: &LiveSecrets,
    environment: &mut AwsEnvironment,
) -> Result<(), AwsReadError> {
    environment.mantle_api_key = read_secret(secrets, BEDROCK_MANTLE_API_KEY).await?;
    if environment.mantle_api_key.is_none() {
        environment.bearer_token = read_secret(secrets, AWS_BEARER_TOKEN_BEDROCK).await?;
    }
    Ok(())
}

// what LiteLLM keeps of one get_secret answer it reads as plain text
#[derive(Debug, Clone, Copy)]
enum Kept {
    // isinstance(..., str): an empty text stays and a boolean is dropped
    AnyText,
    // get_secret_str for a region or a base, which is no credential: an empty text and a boolean both read as unset
    NonEmpty,
}

async fn read_text(
    secrets: &LiveSecrets,
    name: &'static str,
    kept: Kept,
) -> Result<Option<String>, AwsReadError> {
    let answer = match kept {
        Kept::AnyText => secrets.secret_if_text(name).await,
        Kept::NonEmpty => secrets
            .secret_str(name)
            .await
            .map(|secret| secret.map(|text| text.expose_secret().to_owned())),
    };
    answer.map_err(|source| AwsReadError { name, source })
}

// get_secret_str, so an empty text and a boolean both read as unset
async fn read_secret(
    secrets: &LiveSecrets,
    name: &'static str,
) -> Result<Option<SecretString>, AwsReadError> {
    secrets
        .secret_str(name)
        .await
        .map_err(|source| AwsReadError { name, source })
}
