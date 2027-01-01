use super::BedrockChat;
use super::gateway::provider_error;
use super::runtime::BedrockRuntime;
use crate::operation::{OperationError, OperationRequest, RequestKind};
use crate::prepared::deployment::Deployment;
use crate::provider::credentials::{Passed, Resolved};
use betterlite_bedrock::aws_endpoints::live_reads::{
    AwsEnvironment, AwsRead, AwsReadError, read_environment,
};
use betterlite_bedrock::aws_endpoints::region::validate_region;
use betterlite_bedrock::mantle_inputs::region::split_region_prefix;
use betterlite_bedrock::model_routes::{BedrockRoute, named_route};
use betterlite_bedrock::nova_chat::direct::{
    API_BASE_VARIABLE, API_KEY_VARIABLE, DEFAULT_API_BASE,
};
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};

const ENDPOINT: &str = "aws_bedrock_runtime_endpoint";
const CONVERSE_WRAPPERS: [&str; 3] = ["bedrock/converse/", "bedrock/", "converse/"];

pub(super) async fn stage(
    provider: BedrockChat,
    request: &OperationRequest,
    deployment: &mut Deployment,
) -> Result<(), OperationError> {
    if provider == BedrockChat::Nova {
        return nova(deployment).await;
    }
    // a deployment without its Bedrock runtime reads nothing, so prepare answers the unavailable error as before
    let Some(plan) = stage_plan(provider, request, deployment) else {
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
) -> Option<StagePlan> {
    let (shared, runtime, index) = deployment.bedrock().ok()?;
    let aws = attempt_settings(runtime, index, deployment)?;
    // _get_aws_region_name rejects a malformed region before any read, so prepare answers its error with nothing read
    validate_region(aws.region_name.as_deref()).ok()?;
    let reads = if provider == BedrockChat::Mantle {
        mantle_reads(&aws, deployment)
    } else {
        let prefixed = request_model_id(request).is_none() && converse_region(&deployment.model);
        runtime_reads(&aws, deployment, prefixed)
    };
    let staged = deployment.aws_environment.as_ref();
    let keys = staged.and_then(|read| read.attempt_keys.as_ref());
    let dropped = keys.is_some_and(|attempt| attempt.dropped.iter().any(|name| name == ENDPOINT));
    let routed = keys.and_then(|attempt| attempt.runtime_endpoint.clone());
    let targets = runtime.settings.embedding_targets.get(index);
    let configured = routed.or_else(|| targets.and_then(|(_, endpoint)| endpoint.clone()));
    Some(StagePlan {
        secrets: shared.secrets.clone(),
        reads,
        trusted: configured.filter(|_| !dropped && provider == BedrockChat::Runtime),
    })
}

// the model_id a call names, which converse_handler.py encodes as given and never reads a region prefix from
fn request_model_id(request: &OperationRequest) -> Option<&str> {
    let (RequestKind::Chat(chat) | RequestKind::Stream(chat)) = request.kind() else {
        return None;
    };
    chat.request.passthrough.get("model_id")?.as_str()
}

// converse_handler.py moves a listed region prefix into aws_region_name before _get_aws_region_name reads the environment
fn converse_region(model: &str) -> bool {
    if named_route(model) != Some(BedrockRoute::Converse) {
        return false;
    }
    let wrapped = CONVERSE_WRAPPERS
        .iter()
        .find_map(|wrapper| model.strip_prefix(wrapper));
    let (region, _) = split_region_prefix(wrapped.unwrap_or(model));
    region.is_some()
}

// The slot's settings for one call: the row's own region instead of the one AWS_REGION_NAME filled at load, under the attempt's merged parameters.
pub(super) fn attempt_settings(
    runtime: &BedrockRuntime,
    index: usize,
    deployment: &Deployment,
) -> Option<AwsSettings> {
    let mut settings = runtime.settings.deployments.get(index)?.clone();
    let targets = runtime.settings.embedding_targets.get(index);
    settings.region_name = targets.and_then(|(region, _)| region.clone());
    let staged = deployment.aws_environment.as_ref();
    let Some(keys) = staged.and_then(|read| read.attempt_keys.as_ref()) else {
        return Some(settings);
    };
    let attempt = keys.clone();
    settings.access_key_id = attempt.access_key_id.or(settings.access_key_id);
    settings.secret_access_key = attempt.secret_access_key.or(settings.secret_access_key);
    settings.session_token = attempt.session_token.or(settings.session_token);
    settings.region_name = attempt.region_name.or(settings.region_name);
    settings.session_name = attempt.session_name.or(settings.session_name);
    settings.profile_name = attempt.profile_name.or(settings.profile_name);
    settings.role_name = attempt.role_name.or(settings.role_name);
    settings.web_identity_token = attempt.web_identity_token.or(settings.web_identity_token);
    settings.external_id = attempt.external_id.or(settings.external_id);
    settings.session_tags = attempt.session_tags.or(settings.session_tags);
    settings.sts_endpoint = attempt.sts_endpoint.or(settings.sts_endpoint);
    for name in &attempt.dropped {
        drop_field(&mut settings, name);
    }
    Some(settings)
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
fn runtime_reads(aws: &AwsSettings, deployment: &Deployment, prefixed: bool) -> Vec<AwsRead> {
    // the bedrock/mantle/ URL reads BEDROCK_MANTLE_API_BASE and never calls get_runtime_endpoint
    let mantle_route = named_route(&deployment.model) == Some(BedrockRoute::Mantle);
    let mut reads = Vec::new();
    if aws.region_name.is_none() && !prefixed {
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
