use super::BedrockChat;
use super::gateway::{provider_error, rejected, unavailable};
use super::runtime::BedrockRuntime;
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
use serde::{Deserialize as _, de::DeserializeOwned};

pub(super) async fn stage(
    provider: BedrockChat,
    chat: &ChatOperation,
    deployment: &mut Deployment,
) -> Result<(), OperationError> {
    if provider == BedrockChat::Nova {
        return nova(deployment).await;
    }
    // the reads are chosen and the secrets cloned before the await, since bedrock() borrows the whole deployment
    let (secrets, reads) = {
        // a deployment without its Bedrock runtime reads nothing, so prepare answers the unavailable error as before
        let Ok((shared, runtime, index)) = deployment.bedrock() else {
            return Ok(());
        };
        let Some(aws) = runtime.settings.deployments.get(index) else {
            return Ok(());
        };
        let region = setting(chat, "aws_region_name", aws.region_name.as_ref())?;
        let reads = if provider == BedrockChat::Mantle {
            mantle_reads(region.as_deref(), deployment)
        } else {
            runtime_reads(region.as_deref(), deployment)
        };
        (shared.secrets.clone(), reads)
    };
    let environment = read_environment(&secrets, &reads)
        .await
        .map_err(|error| provider_error(500, error))?;
    deployment.aws_environment = Some(environment);
    Ok(())
}

pub(super) fn setting<T: Clone + DeserializeOwned>(
    chat: &ChatOperation,
    field: &'static str,
    configured: Option<&T>,
) -> Result<Option<T>, OperationError> {
    let value = chat.request.passthrough.get(field).map(Option::deserialize);
    let supplied = value
        .transpose()
        .map_err(|source| rejected(AuthError::Field { field, source }))?;
    Ok(supplied.flatten().or_else(|| configured.cloned()))
}

pub(super) fn settings(
    runtime: &BedrockRuntime,
    index: usize,
    chat: &ChatOperation,
) -> Result<AwsSettings, OperationError> {
    let deployments = &runtime.settings.deployments;
    let base = deployments.get(index).ok_or_else(unavailable)?;
    Ok(AwsSettings {
        access_key_id: setting(chat, "aws_access_key_id", base.access_key_id.as_ref())?,
        secret_access_key: setting(
            chat,
            "aws_secret_access_key",
            base.secret_access_key.as_ref(),
        )?,
        session_token: setting(chat, "aws_session_token", base.session_token.as_ref())?,
        region_name: setting(chat, "aws_region_name", base.region_name.as_ref())?,
        session_name: setting(chat, "aws_session_name", base.session_name.as_ref())?,
        profile_name: setting(chat, "aws_profile_name", base.profile_name.as_ref())?,
        role_name: setting(chat, "aws_role_name", base.role_name.as_ref())?,
        web_identity_token: setting(
            chat,
            "aws_web_identity_token",
            base.web_identity_token.as_ref(),
        )?,
        external_id: setting(chat, "aws_external_id", base.external_id.as_ref())?,
        session_tags: setting(chat, "aws_session_tags", base.session_tags.as_ref())?,
        // The STS destination comes from trusted configuration.
        sts_endpoint: base.sts_endpoint.clone(),
        role_arn: base.role_arn.clone(),
        web_identity_token_file: base.web_identity_token_file.clone(),
        bearer_token: base.bearer_token.clone(),
    })
}

// converse_handler's order: the region the deployment does not name, the bearer when the call has no api_key, then the endpoint
fn runtime_reads(region: Option<&str>, deployment: &Deployment) -> Vec<AwsRead> {
    // the bedrock/mantle/ URL reads BEDROCK_MANTLE_API_BASE and never calls get_runtime_endpoint
    let mantle_route = named_route(&deployment.model) == Some(BedrockRoute::Mantle);
    let mut reads = Vec::new();
    if region.is_none() {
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
fn mantle_reads(region: Option<&str>, deployment: &Deployment) -> Vec<AwsRead> {
    let named = region.is_some_and(|name| !name.is_empty());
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
