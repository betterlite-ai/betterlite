use super::BedrockChat;
use super::gateway::{ROUTED_BEDROCK, provider_error, rejected, unavailable};
use super::transform::Inputs;
use crate::operation::{ChatOperation, OperationError};
use crate::prepared::deployment::Deployment;
use crate::provider::credentials::{Passed, Resolved};
use betterlite_bedrock::aws_endpoints::live_reads::{
    AwsEnvironment, AwsRead, AwsReadError, read_environment,
};
use betterlite_bedrock::aws_settings::AuthError;
use betterlite_bedrock::mantle_inputs::region::split_region_prefix;
use betterlite_bedrock::model_routes::{BedrockRoute, named_route};
use betterlite_bedrock::nova_chat::direct::{
    API_BASE_VARIABLE, API_KEY_VARIABLE, DEFAULT_API_BASE,
};
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize as _;
use serde::de::DeserializeOwned;

pub(super) async fn stage(
    provider: BedrockChat,
    chat: Option<&ChatOperation>,
    deployment: &mut Deployment,
) -> Result<(), OperationError> {
    if provider == BedrockChat::Nova {
        return nova(deployment).await;
    }
    // the reads are chosen and the secrets cloned before the await, since bedrock() borrows the whole deployment
    let (secrets, mut reads) = {
        // a deployment without its Bedrock runtime reads nothing, so prepare answers the unavailable error as before
        let Ok((shared, runtime, index)) = deployment.bedrock() else {
            return Ok(());
        };
        let Some(mut aws) = runtime.settings.deployments.get(index).cloned() else {
            return Ok(());
        };
        aws.region_name = setting(chat, "aws_region_name", aws.region_name)?;
        let reads = if provider == BedrockChat::Mantle {
            mantle_reads(&aws, deployment)
        } else {
            runtime_reads(&aws, deployment)
        };
        (shared.secrets.clone(), reads)
    };
    let endpoint: Option<String> = setting(None, "aws_bedrock_runtime_endpoint", None)?;
    if provider == BedrockChat::Runtime
        && let Some(url) = endpoint.as_ref().filter(|url| !url.is_empty())
    {
        if reads.contains(&AwsRead::MantleApiBase) {
            deployment.api_base.clone_from(url);
        }
        reads.retain(|read| !matches!(read, AwsRead::RuntimeEndpoint | AwsRead::MantleApiBase));
    }
    let mut environment = read_environment(&secrets, &reads)
        .await
        .map_err(|error| provider_error(500, error))?;
    environment.runtime_endpoint = endpoint.or(environment.runtime_endpoint);
    deployment.aws_environment = Some(environment);
    Ok(())
}

pub(super) fn setting<T: DeserializeOwned>(
    chat: Option<&ChatOperation>,
    field: &'static str,
    configured: Option<T>,
) -> Result<Option<T>, OperationError> {
    let invalid = |source| rejected(AuthError::Field { field, source });
    let routed = ROUTED_BEDROCK
        .try_with(|params| params.get(field).map(serde_json::to_value).transpose())
        .unwrap_or(Ok(None))
        .map_err(invalid)?
        .filter(|_| chat.is_some() || field.ends_with("_endpoint"));
    let value = routed
        .as_ref()
        .or_else(|| chat.and_then(|call| call.request.passthrough.get(field)));
    match value {
        Some(raw) if field == "aws_sts_endpoint" || !raw.is_null() => {
            Option::deserialize(raw).map_err(invalid)
        }
        Some(_) | None => Ok(configured),
    }
}

pub(super) fn settings(input: &Inputs<'_>) -> Result<AwsSettings, OperationError> {
    let rows = &input.runtime.settings.deployments;
    let mut aws = rows.get(input.index).cloned().ok_or_else(unavailable)?;
    let chat = (!input.call.stream.0).then_some(input.chat);
    aws.access_key_id = setting(chat, "aws_access_key_id", aws.access_key_id)?;
    aws.secret_access_key = setting(chat, "aws_secret_access_key", aws.secret_access_key)?;
    aws.session_token = setting(chat, "aws_session_token", aws.session_token)?;
    aws.region_name = setting(chat, "aws_region_name", aws.region_name)?;
    aws.session_name = setting(chat, "aws_session_name", aws.session_name)?;
    aws.profile_name = setting(chat, "aws_profile_name", aws.profile_name)?;
    aws.role_name = setting(chat, "aws_role_name", aws.role_name)?;
    aws.web_identity_token = setting(chat, "aws_web_identity_token", aws.web_identity_token)?;
    aws.sts_endpoint = setting(None, "aws_sts_endpoint", aws.sts_endpoint)?;
    aws.external_id = setting(chat, "aws_external_id", aws.external_id)?;
    aws.session_tags = setting(chat, "aws_session_tags", aws.session_tags)?;
    Ok(aws)
}

// converse_handler's order: the region the deployment does not name, the bearer when the call has no api_key, then the endpoint
fn runtime_reads(aws: &AwsSettings, deployment: &Deployment) -> Vec<AwsRead> {
    // the bedrock/mantle/ URL reads BEDROCK_MANTLE_API_BASE and never calls get_runtime_endpoint
    let mantle_route = named_route(&deployment.model) == Some(BedrockRoute::Mantle);
    let mut reads = Vec::new();
    if aws.region_name.is_none() {
        reads.push(AwsRead::RegionNames);
    }
    if mantle_route && deployment.api_base.is_empty() {
        reads.push(AwsRead::MantleApiBase);
    }
    if deployment.api_key.is_none() {
        reads.push(AwsRead::BearerToken);
    }
    if !mantle_route {
        reads.push(AwsRead::RuntimeEndpoint);
    }
    reads
}

// _get_openai_compatible_provider_info's order: the region nothing names, the base, then the bearer the call lacks
fn mantle_reads(aws: &AwsSettings, deployment: &Deployment) -> Vec<AwsRead> {
    let named = aws
        .region_name
        .as_deref()
        .is_some_and(|region| !region.is_empty());
    let (prefixed, _) = split_region_prefix(&deployment.model);
    let passed = Passed::from(deployment);
    [
        (!named && prefixed.is_none(), AwsRead::MantleRegion),
        (passed.api_base.is_none(), AwsRead::MantleApiBase),
        (passed.api_key.is_none(), AwsRead::MantleBearer),
    ]
    .into_iter()
    .filter_map(|(unset, read)| unset.then_some(read))
    .collect()
}

// the sources main.py's amazon_nova arm tries before each variable, cloned out of the deployment
struct NovaSources {
    secrets: LiveSecrets,
    key: Option<SecretString>,
    fallback_key: Option<SecretString>,
    base: Option<String>,
}

// main.py reads the key, then the base, each variable only when every source before it is unset or empty
async fn nova(deployment: &mut Deployment) -> Result<(), OperationError> {
    let Some(sources) = nova_sources(deployment) else {
        return Ok(());
    };
    let api_key = match sources.key {
        Some(key) => Some(key),
        None => read(&sources.secrets, API_KEY_VARIABLE)
            .await?
            .or(sources.fallback_key),
    };
    let api_base = match sources.base {
        Some(base) => base,
        None => read(&sources.secrets, API_BASE_VARIABLE)
            .await?
            .map_or_else(
                || DEFAULT_API_BASE.to_owned(),
                |base| base.expose_secret().to_owned(),
            ),
    };
    Resolved {
        api_key,
        api_base: Some(api_base),
    }
    .apply(deployment);
    // marks the call staged, so compose leaves out the AMAZON_NOVA_API_KEY copy taken at load
    deployment.aws_environment = Some(AwsEnvironment::default());
    Ok(())
}

fn nova_sources(deployment: &Deployment) -> Option<NovaSources> {
    let (shared, runtime, _) = deployment.bedrock().ok()?;
    let globals = &runtime.globals;
    let passed = Passed::from(deployment);
    let module_key = globals
        .nova
        .amazon_nova_api_key
        .as_ref()
        .filter(|key| !key.expose_secret().is_empty());
    let module_base = globals.api_base.as_deref().filter(|base| !base.is_empty());
    Some(NovaSources {
        secrets: shared.secrets.clone(),
        key: passed.api_key.or(module_key).cloned(),
        fallback_key: globals
            .api_key
            .clone()
            .filter(|key| !key.expose_secret().is_empty()),
        base: passed.api_base.or(module_base).map(str::to_owned),
    })
}

// get_secret_str, whose failure answers a 500 that names the variable and no value
async fn read(
    secrets: &LiveSecrets,
    name: &'static str,
) -> Result<Option<SecretString>, OperationError> {
    secrets
        .secret_str(name)
        .await
        .map_err(|source| provider_error(500, AwsReadError { name, source }))
}
