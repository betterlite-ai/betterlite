use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::SecretString;
use thiserror::Error;

mod tests;

pub const AWS_REGION_NAME: &str = "AWS_REGION_NAME";
pub const AWS_REGION: &str = "AWS_REGION";
pub const AWS_BEDROCK_RUNTIME_ENDPOINT: &str = "AWS_BEDROCK_RUNTIME_ENDPOINT";
pub const AWS_BEARER_TOKEN_BEDROCK: &str = "AWS_BEARER_TOKEN_BEDROCK";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AwsRead {
    RegionNames,
    BearerToken,
    RuntimeEndpoint,
}

// the get_secret answers base_aws_llm.py reads per call; a name the caller did not ask for stays None
#[derive(Debug, Clone, Default)]
pub struct AwsEnvironment {
    pub region_name: Option<String>,
    pub region: Option<String>,
    pub runtime_endpoint: Option<String>,
    pub bearer_token: Option<SecretString>,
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
                environment.region_name = read_text(secrets, AWS_REGION_NAME).await?;
                environment.region = read_text(secrets, AWS_REGION).await?;
            }
            // get_secret_str followed by `token or None`, so an empty text and a boolean are both unset
            AwsRead::BearerToken => {
                environment.bearer_token = secrets
                    .secret_str(AWS_BEARER_TOKEN_BEDROCK)
                    .await
                    .map_err(|source| AwsReadError {
                        name: AWS_BEARER_TOKEN_BEDROCK,
                        source,
                    })?;
            }
            AwsRead::RuntimeEndpoint => {
                environment.runtime_endpoint =
                    read_text(secrets, AWS_BEDROCK_RUNTIME_ENDPOINT).await?;
            }
        }
    }
    Ok(environment)
}

// LiteLLM keeps the answer only when isinstance(..., str), so an empty text stays and a boolean is dropped
async fn read_text(
    secrets: &LiveSecrets,
    name: &'static str,
) -> Result<Option<String>, AwsReadError> {
    secrets
        .secret_if_text(name)
        .await
        .map_err(|source| AwsReadError { name, source })
}
