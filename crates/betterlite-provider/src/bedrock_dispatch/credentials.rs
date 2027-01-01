use super::BedrockChat;
use super::gateway::provider_error;
use super::request::{attempt_settings, region_facts};
use crate::operation::{OperationError, OperationRequest};
use crate::prepared::deployment::Deployment;
use crate::provider::credentials::{Passed, Resolved};
use betterlite_bedrock::aws_endpoints::live_reads::{
    AwsEnvironment, AwsRead, AwsReadError, read_environment,
};
use betterlite_bedrock::aws_endpoints::region::{LlmRegion, llm_region_name};
use betterlite_bedrock::mantle_inputs::chat_endpoint::{ChatEndpointParams, chat_endpoint_inputs};
use betterlite_bedrock::mantle_inputs::records::MantleGlobals;
use betterlite_bedrock::mantle_inputs::region::split_region_prefix;
use betterlite_bedrock::model_routes::{BedrockRoute, ParamMap, named_route};
use betterlite_bedrock::nova_chat::direct::{
    API_BASE_VARIABLE, API_KEY_VARIABLE, DEFAULT_API_BASE,
};
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};

const ENDPOINT: &str = "aws_bedrock_runtime_endpoint";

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
    let mut environment = read_in_order(&plan, &deployment.model).await?;
    // get_runtime_endpoint reads the secret first, then takes the deployment's own endpoint over it; the Mantle URL takes it as given in place of an unset api_base
    let mantle_base = named_route(&deployment.model) == Some(BedrockRoute::Mantle)
        && deployment.api_base.is_empty();
    match plan.trusted {
        Some(endpoint) if mantle_base => deployment.api_base = endpoint,
        Some(endpoint) => environment.runtime_endpoint = Some(endpoint),
        None => {}
    }
    let seeded = deployment.aws_environment.take();
    let carried = seeded.and_then(|attempt| attempt.attempt_keys);
    let startup = carried.is_none();
    let keys = environment.attempt_keys.insert(carried.unwrap_or_default());
    // signing_settings takes the carrier's keys, so a startup carrier holds the slot's own
    if startup {
        keys.access_key_id.clone_from(&plan.settings.access_key_id);
        keys.secret_access_key
            .clone_from(&plan.settings.secret_access_key);
        keys.session_token.clone_from(&plan.settings.session_token);
    }
    keys.resolved = Some(plan.settings);
    deployment.aws_environment = Some(environment);
    Ok(())
}

// _get_aws_region_name, or direct Mantle's own region choice, validates the region it picked before the base, bearer and endpoint reads, so a bad one reads nothing more
async fn read_in_order(plan: &StagePlan, model: &str) -> Result<AwsEnvironment, OperationError> {
    let first = plan.reads.first();
    let split = usize::from(matches!(
        first,
        Some(AwsRead::RegionNames | AwsRead::MantleRegion)
    ));
    let (regions, rest) = plan.reads.split_at(split);
    let failed = |error: AwsReadError| provider_error(500, error);
    let environment = read_environment(&plan.secrets, regions)
        .await
        .map_err(failed)?;
    if !region_valid(plan, model, &environment) {
        return Ok(environment);
    }
    let mut later = read_environment(&plan.secrets, rest)
        .await
        .map_err(failed)?;
    later.region_name = later.region_name.or(environment.region_name);
    later.region = later.region.or(environment.region);
    later.mantle_region = later.mantle_region.or(environment.mantle_region);
    Ok(later)
}

fn region_valid(plan: &StagePlan, model: &str, environment: &AwsEnvironment) -> bool {
    let explicit = plan.settings.region_name.as_deref();
    if plan.mantle {
        let params = ChatEndpointParams {
            model: Some(model),
            api_base: None,
            api_key: None,
            aws_region_name: explicit,
        };
        let globals = MantleGlobals::from(environment);
        chat_endpoint_inputs(params, &globals, &ParamMap::new()).is_ok()
    } else {
        llm_region_name(LlmRegion {
            explicit: explicit.or(plan.path_region.as_deref()),
            model: Some(model),
            model_id: plan.model_id.as_deref(),
            environment_region_name: environment.region_name.as_deref(),
            environment_region: environment.region.as_deref(),
            session_region: plan.session_region.as_deref(),
        })
        .is_ok()
    }
}

// the reads are chosen and the secrets cloned before the await, since bedrock() borrows the whole deployment
struct StagePlan {
    secrets: LiveSecrets,
    reads: Vec<AwsRead>,
    trusted: Option<String>,
    settings: AwsSettings,
    model_id: Option<String>,
    path_region: Option<String>,
    mantle: bool,
    session_region: Option<String>,
}

fn stage_plan(
    provider: BedrockChat,
    request: &OperationRequest,
    deployment: &Deployment,
) -> Option<StagePlan> {
    let (shared, runtime, index) = deployment.bedrock().ok()?;
    let settings = attempt_settings(runtime, index, deployment)?.into_owned();
    let (path_region, model_id) = region_facts(request, deployment)?;
    let staged = deployment.aws_environment.as_ref();
    let keys = staged.and_then(|read| read.attempt_keys.as_ref());
    let dropped = keys.is_some_and(|attempt| attempt.dropped.iter().any(|name| name == ENDPOINT));
    let routed = keys.and_then(|attempt| attempt.runtime_endpoint.clone());
    let targets = runtime.settings.embedding_targets.get(index);
    let configured = routed.or_else(|| targets?.1.clone());
    let trusted = configured.filter(|_| !dropped && provider == BedrockChat::Runtime);
    let mantle = provider == BedrockChat::Mantle;
    let mut reads = if mantle {
        mantle_reads(&settings, deployment)
    } else {
        runtime_reads(&settings, deployment, path_region.is_some())
    };
    reads.retain(|read| trusted.is_none() || *read != AwsRead::MantleApiBase);
    Some(StagePlan {
        secrets: shared.secrets.clone(),
        reads,
        trusted,
        settings,
        model_id,
        path_region,
        mantle,
        session_region: runtime.endpoints.session_region.clone(),
    })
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
