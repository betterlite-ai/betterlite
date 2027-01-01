use super::BedrockChat;
use super::gateway::provider_error;
use super::request::{drop_field, merged_settings, plan_request};
use super::selection;
use crate::bedrock_dispatch_contract::BedrockPlanRequest;
use crate::operation::{OperationError, OperationRequest, RequestKind};
use crate::prepared::deployment::Deployment;
use crate::provider::credentials::{Passed, Resolved};
use betterlite_bedrock::aws_endpoints::live_reads::{
    AwsEnvironment, AwsRead, AwsReadError, read_environment,
};
use betterlite_bedrock::aws_endpoints::region::{LlmRegion, llm_region_name};
use betterlite_bedrock::mantle_inputs::chat_endpoint::{ChatEndpointParams, chat_endpoint_inputs};
use betterlite_bedrock::mantle_inputs::records::MantleGlobals;
use betterlite_bedrock::mantle_inputs::region::split_region_prefix;
use betterlite_bedrock::model_routes::without_bedrock_route_prefix;
use betterlite_bedrock::model_routes::{BedrockRoute, ModelRouteSelector, ParamMap};
use betterlite_bedrock::nova_chat::direct::{
    API_BASE_VARIABLE, API_KEY_VARIABLE, DEFAULT_API_BASE,
};
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_context::bedrock_model::split_bedrock_region_path;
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
    let Some(plan) = stage_plan(provider, request, deployment) else {
        return Ok(());
    };
    let mut environment = read_in_order(&plan, &deployment.model)
        .await
        .map_err(|error| provider_error(500, error))?;
    let mantle_base = plan.route == BedrockRoute::Mantle && deployment.api_base.is_empty();
    match plan.trusted {
        Some(endpoint) if mantle_base => deployment.api_base = endpoint,
        Some(endpoint) => environment.runtime_endpoint = Some(endpoint),
        None => {}
    }
    let seeded = deployment.aws_environment.take();
    environment.attempt_keys = seeded.and_then(|attempt| attempt.attempt_keys);
    let startup = environment.attempt_keys.is_none();
    let keys = environment.attempt_keys.get_or_insert_default();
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

async fn read_in_order(plan: &StagePlan, model: &str) -> Result<AwsEnvironment, AwsReadError> {
    let first = plan.reads.first();
    let region = matches!(first, Some(AwsRead::RegionNames | AwsRead::MantleRegion));
    let (regions, rest) = plan.reads.split_at(usize::from(region));
    let environment = read_environment(&plan.secrets, regions).await?;
    if !region_valid(plan, model, &environment) {
        return Ok(environment);
    }
    let mut later = read_environment(&plan.secrets, rest).await?;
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
            explicit: explicit.or(plan.request.aws_region_name.as_deref()),
            model: Some(model),
            model_id: plan.request.model_id.as_deref(),
            environment_region_name: environment.region_name.as_deref(),
            environment_region: environment.region.as_deref(),
            session_region: plan.session_region.as_deref(),
        })
        .is_ok()
    }
}

struct StagePlan {
    secrets: LiveSecrets,
    reads: Vec<AwsRead>,
    trusted: Option<String>,
    settings: AwsSettings,
    route: BedrockRoute,
    request: BedrockPlanRequest,
    mantle: bool,
    session_region: Option<String>,
}

fn stage_plan(
    provider: BedrockChat,
    request: &OperationRequest,
    deployment: &Deployment,
) -> Option<StagePlan> {
    let (shared, runtime, index) = deployment.bedrock().ok()?;
    let staged = deployment.aws_environment.as_ref();
    let keys = staged.and_then(|read| read.attempt_keys.as_ref());
    let mut settings = merged_settings(runtime, index, keys)?;
    let (route, planned) = routed_plan(request, deployment)?;
    let seeded = keys.into_iter().flat_map(|attempt| &attempt.dropped);
    let mut dropped = false;
    for name in planned.additional_drop_params.iter().chain(seeded) {
        drop_field(&mut settings, name);
        dropped |= name == "aws_bedrock_runtime_endpoint";
    }
    let routed = keys.and_then(|attempt| attempt.runtime_endpoint.clone());
    let targets = runtime.settings.embedding_targets.get(index);
    let configured = routed.or_else(|| targets?.1.clone());
    let trusted = configured.filter(|_| !dropped && provider == BedrockChat::Runtime);
    let mantle = provider == BedrockChat::Mantle;
    let unnamed = settings.region_name.is_none() && planned.aws_region_name.is_none();
    let mut reads = if mantle {
        mantle_reads(&settings, deployment)
    } else {
        runtime_reads(unnamed, deployment, route)
    };
    reads.retain(|read| trusted.is_none() || *read != AwsRead::MantleApiBase);
    Some(StagePlan {
        secrets: shared.secrets.clone(),
        reads,
        trusted,
        settings,
        route,
        request: planned,
        mantle,
        session_region: runtime.endpoints.session_region.clone(),
    })
}

// prepare's plan and route, with the region the model path names standing in for aws_region_name
fn routed_plan(
    request: &OperationRequest,
    deployment: &Deployment,
) -> Option<(BedrockRoute, BedrockPlanRequest)> {
    let (shared, runtime, _) = deployment.bedrock().ok()?;
    let (RequestKind::Chat(chat) | RequestKind::Stream(chat)) = request.kind() else {
        return None;
    };
    let mut plan = plan_request(chat, deployment).ok()?;
    selection::catalog_entries(&shared.map.entries, &mut plan).ok()?;
    let owned = runtime.policy.is_some();
    let selector = ModelRouteSelector::new(&plan.price_map, &plan.converse_models, owned).ok()?;
    let drops = plan.additional_drop_params.as_slice();
    let mut route = selector
        .route_for_request(&plan.model, &plan.request_params, Some(drops))
        .ok()?;
    // get_llm_provider re-routes a converse_like model on its stripped name alone, as resolve does
    if route == BedrockRoute::ConverseLike {
        plan.model = plan.model.replace("converse_like/", "");
        route = selector.route(&plan.model, Some(&ParamMap::new())).ok()?;
    }
    let kept = !drops.iter().any(|name| name == "model_id");
    let converse = route == BedrockRoute::Converse;
    plan.model_id = plan.model_id.filter(|_| kept && converse);
    plan.aws_region_name = if route == BedrockRoute::ChatCompletions {
        split_bedrock_region_path(&plan.model).0
    } else {
        let normalized = without_bedrock_route_prefix(&plan.model);
        let (region, _) =
            split_region_prefix(normalized.strip_prefix("bedrock/").unwrap_or(&normalized));
        region
            .filter(|_| converse && plan.model_id.is_none())
            .map(str::to_owned)
    };
    Some((route, plan))
}

// converse_handler's order: the region the deployment does not name, the bearer when the call has no api_key, then the endpoint
fn runtime_reads(unnamed: bool, deployment: &Deployment, route: BedrockRoute) -> Vec<AwsRead> {
    // the bedrock/mantle/ URL reads BEDROCK_MANTLE_API_BASE and never calls get_runtime_endpoint
    let mantle_route = route == BedrockRoute::Mantle;
    let mut reads = Vec::new();
    if unnamed {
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
