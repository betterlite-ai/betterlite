use super::BedrockChat;
use super::gateway::provider_error;
use crate::operation::{ChatOperation, OperationError, OperationRequest, RequestKind};
use crate::prepared::body::{chat_request_fields, convert, parameter_policy};
use crate::prepared::deployment::Deployment;
use crate::provider::credentials::{Passed, Resolved};
use betterlite_bedrock::aws_endpoints::live_reads::{
    AwsEnvironment, AwsRead, AwsReadError, read_environment,
};
use betterlite_bedrock::aws_settings::AuthParams;
use betterlite_bedrock::mantle_inputs::region::split_region_prefix;
use betterlite_bedrock::model_routes::{BedrockRoute, named_route};
use betterlite_bedrock::nova_chat::direct::{
    API_BASE_VARIABLE, API_KEY_VARIABLE, DEFAULT_API_BASE,
};
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};

pub(super) async fn stage(
    provider: BedrockChat,
    request: &OperationRequest,
    deployment: &mut Deployment,
) -> Result<(), OperationError> {
    if provider == BedrockChat::Nova {
        return nova(deployment).await;
    }
    // a deployment without its Bedrock runtime reads nothing, so prepare answers the unavailable error as before
    let Some(plan) = stage_plan(provider, request, deployment)? else {
        return Ok(());
    };
    let mut environment = read_environment(&plan.secrets, &plan.reads)
        .await
        .map_err(|error| provider_error(500, error))?;
    // get_runtime_endpoint reads the secret first, then takes the deployment's own endpoint over it
    if let Some(endpoint) = plan.trusted {
        environment.runtime_endpoint = Some(endpoint);
    }
    let seeded = deployment.aws_environment.take();
    environment.attempt_keys = seeded.and_then(|attempt| attempt.attempt_keys);
    deployment.aws_environment = Some(environment);
    Ok(())
}

// the reads are chosen and the secrets cloned before the await, since bedrock() borrows the whole deployment
struct StagePlan {
    secrets: LiveSecrets,
    reads: Vec<AwsRead>,
    trusted: Option<String>,
}

fn stage_plan(
    provider: BedrockChat,
    request: &OperationRequest,
    deployment: &Deployment,
) -> Result<Option<StagePlan>, OperationError> {
    let Ok((shared, runtime, index)) = deployment.bedrock() else {
        return Ok(None);
    };
    let Some(loaded) = runtime.settings.deployments.get(index) else {
        return Ok(None);
    };
    let (RequestKind::Chat(chat) | RequestKind::Stream(chat)) = request.kind() else {
        return Ok(None);
    };
    let (aws, drops) = attempt_settings(loaded, chat, deployment)?;
    let reads = if provider == BedrockChat::Mantle {
        mantle_reads(&aws, deployment)
    } else {
        runtime_reads(&aws, deployment)
    };
    let kept = !drops
        .iter()
        .any(|name| name == "aws_bedrock_runtime_endpoint");
    let targets = runtime.settings.embedding_targets.get(index);
    let configured = targets.and_then(|(_, endpoint)| endpoint.clone());
    Ok(Some(StagePlan {
        secrets: shared.secrets.clone(),
        reads,
        trusted: configured.filter(|_| kept && provider == BedrockChat::Runtime),
    }))
}

// router.py merges the row and the kwargs into one call, and a listed field never reaches credential resolution
pub(super) fn attempt_settings(
    loaded: &AwsSettings,
    chat: &ChatOperation,
    deployment: &Deployment,
) -> Result<(AwsSettings, Vec<String>), OperationError> {
    let fields = chat_request_fields(&chat.request)?.params;
    let (policy, _) = parameter_policy(&fields, deployment)?;
    let routed: AuthParams = convert(&fields)?;
    let region = fields
        .get("aws_region_name")
        .map(convert::<_, Option<String>>)
        .transpose()?
        .flatten();
    let mut settings = loaded.clone();
    settings.access_key_id = routed.aws_access_key_id.or(settings.access_key_id);
    settings.secret_access_key = routed.aws_secret_access_key.or(settings.secret_access_key);
    settings.session_token = routed.aws_session_token.or(settings.session_token);
    settings.region_name = region.or(settings.region_name);
    settings.session_name = routed.aws_session_name.or(settings.session_name);
    settings.profile_name = routed.aws_profile_name.or(settings.profile_name);
    settings.role_name = routed.aws_role_name.or(settings.role_name);
    settings.web_identity_token = routed
        .aws_web_identity_token
        .or(settings.web_identity_token);
    settings.external_id = routed.aws_external_id.or(settings.external_id);
    settings.session_tags = routed.aws_session_tags.or(settings.session_tags);
    for name in &policy.additional_drop_params {
        drop_field(&mut settings, name);
    }
    Ok((settings, policy.additional_drop_params))
}

fn drop_field(settings: &mut AwsSettings, name: &str) {
    match name {
        "aws_access_key_id" => settings.access_key_id = None,
        "aws_secret_access_key" => settings.secret_access_key = None,
        "aws_session_token" => settings.session_token = None,
        "aws_region_name" => settings.region_name = None,
        "aws_session_name" => settings.session_name = None,
        "aws_profile_name" => settings.profile_name = None,
        "aws_role_name" => settings.role_name = None,
        "aws_web_identity_token" => settings.web_identity_token = None,
        "aws_sts_endpoint" => settings.sts_endpoint = None,
        "aws_external_id" => settings.external_id = None,
        "aws_session_tags" => settings.session_tags = None,
        _ => {}
    }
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
