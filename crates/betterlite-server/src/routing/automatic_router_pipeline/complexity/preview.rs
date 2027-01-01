use super::{
    Arc, Attempt, DeploymentSpec, ErrorClass, HookCall, Json, JsonMap, PreRoutingResponse,
    ServerHook, internal, messages, route, transcode,
};
use crate::{
    app::inference::router_calls::route_embedder::RouterRouteEmbedder,
    routing::strategy_registration::{
        LiveStrategies,
        catalog::{CatalogError, catalog_config},
    },
};
use arc_swap::ArcSwap;
use betterlite_openai::chat::ChatMessage;
use betterlite_prompts::message_content::Message;
use betterlite_router::{
    catalog_updates::catalog::DeploymentCatalog,
    complexity_placement_gates::vision::{CatalogVision, model_declares_vision_support},
    pre_routing_registry::Request as HookRequest,
    strategy_registration::{
        Ports, StrategyRegistration,
        declarations::{Declarations, Marker, declarations},
        registry::Registries,
    },
};
use betterlite_server_inference::auto_router_preview::{Request, decision::DecisionError as Error};
use betterlite_server_management::member_router_writes::body::{CONFIG_FIELD, text};
use rand::{make_rng, rngs::StdRng};
use std::{collections::BTreeMap, sync::Mutex};
use tokio::sync::Semaphore;

type Snapshot = Arc<Registries<RouterRouteEmbedder>>;

fn construction(error: CatalogError) -> Error {
    match error {
        CatalogError::Config(source) => Error::Config(Box::new(source)),
        CatalogError::Worker(source) => Error::Worker(source),
        CatalogError::Registration(source) => Error::Configuration(Box::new(source)),
    }
}

pub(crate) fn declared(
    catalog: &DeploymentCatalog,
    live: &LiveStrategies,
    marker: &mut DeploymentSpec,
    default_model: Option<String>,
) -> Result<Declarations, Error> {
    // These constructor inputs have no config section. Keep them out of the config loader.
    let Some(Json::Object(fields)) = marker.litellm_params.get_mut(CONFIG_FIELD) else {
        return Err(Error::WrongKind);
    };
    let mut take = |key: &str| text(fields.shift_remove(key).as_ref()).map(str::to_owned);
    let fallback = take("default_model");
    let tier = take("fallback_tier");
    let prompt = take("classification_prompt");
    let examples = take("classification_examples");
    let config = catalog_config([&*marker]).map_err(construction)?;
    let mut result = declarations(&config).map_err(Box::new)?;
    let deployment = result.markers.first_mut().ok_or(Error::NoDecision)?;
    let Marker::Complexity(settings) = &mut deployment.marker else {
        return Err(Error::NoDecision);
    };
    // Registration requires a string. Placement reads presence from the request itself.
    settings.default_model = Some(default_model.or(fallback).unwrap_or_default());
    settings.configured = true;
    settings.fallback_tier = tier;
    settings.classification_prompt = prompt;
    settings.classification_examples = examples;
    if let Some(llm) = &settings.classifier.classifier_llm_config {
        let state = live.state.upgrade().ok_or(Error::Missing)?;
        let costs = state.shared.model_cost.load();
        let vision = CatalogVision {
            catalog: &costs.catalog,
        };
        settings.classifier_vision = model_declares_vision_support(&vision, catalog, &llm.model);
    }
    if settings.adaptive.adaptive {
        let current = catalog_config(&catalog.models).map_err(construction)?;
        result.facts = declarations(&current).map_err(Box::new)?.facts;
    }
    Ok(result)
}

fn isolated(
    catalog: &DeploymentCatalog,
    live: &LiveStrategies,
    mut marker: DeploymentSpec,
    default_model: Option<String>,
) -> Result<(Snapshot, DeploymentSpec), Error> {
    let rows = declared(catalog, live, &mut marker, default_model)?;
    let deployment = rows.markers.first().ok_or(Error::NoDecision)?;
    let source = &live.registration.ports;
    let registration = StrategyRegistration {
        ports: Ports {
            embedder: Arc::clone(&source.embedder),
            classifier: source.classifier.clone(),
            capability: source.capability.clone(),
            clock: Arc::clone(&source.clock),
            sampler: source.sampler,
            plugins: BTreeMap::new(),
        },
        published: ArcSwap::from_pointee(Registries::default()),
        writes: Mutex::new(()),
    };
    let built = registration.upsert(None, deployment, &rows.facts);
    drop(built.map_err(Box::new)?);
    Ok((registration.published.load_full(), marker))
}

pub(crate) async fn preview(
    hook: &ServerHook<'_>,
    request: &Request,
    mut kwargs: JsonMap,
    builds: Arc<Semaphore>,
) -> Result<Option<PreRoutingResponse>, Error> {
    let shared = &hook.state.shared;
    let live = shared.strategies.get().ok_or(Error::Missing)?;
    let mut random = make_rng::<StdRng>();
    let mut attempt = hook.attempt(live, &mut random);
    attempt.preview = Some(request);
    let catalog = Arc::clone(&attempt.snapshot.catalog);
    let permit = builds.acquire_owned().await.map_err(|_| Error::Missing)?;
    let owner = Arc::clone(live);
    let marker = DeploymentSpec {
        model_name: request.router_name.clone(),
        litellm_params: request.parameters(),
        // The database loader preserves literal strings in untrusted router parameters.
        model_info: JsonMap::from_iter([("db_model".to_owned(), Json::Bool(true))]),
        extra: JsonMap::new(),
    };
    let fallback = request.default_model.clone();
    let job = move || {
        let _permit = permit;
        isolated(&catalog, &owner, marker, fallback)
    };
    let (strategies, row) = shared.client.tracker.spawn_blocking(job).await??;
    attempt.snapshot.strategies = strategies;
    let entries = &attempt.snapshot.strategies.complexity.entries;
    let rows = entries.get(&request.router_name).ok_or(Error::NoDecision)?;
    let entry = rows.first().ok_or(Error::NoDecision)?;
    let messages: Vec<Message> = transcode(&request.messages).map_err(Error::Messages)?;
    let call = HookCall {
        model: &request.router_name,
        request_kwargs: &mut kwargs,
        messages: Some(&messages),
        input: None,
        specific_deployment: false,
        request: &HookRequest::default(),
    };
    let decision = route(&attempt, &entry.strategy, Some(&row), call);
    Box::pin(decision)
        .await
        .map_err(|e| Error::Routing(Box::new(e)))
}

// Keep all roles on the hook. Only the OpenAI scoring view needs a neutral role for an unknown speaker.
pub(super) async fn resolve(
    attempt: &Attempt<'_>,
    call: &HookCall<'_>,
) -> Result<Vec<ChatMessage>, ErrorClass> {
    if attempt.preview.is_none() {
        return messages::resolve(attempt.service, call).await;
    }
    let mut messages = call.messages.unwrap_or_default().to_vec();
    for message in &mut messages {
        if !matches!(
            message.role.as_str(),
            "user" | "system" | "developer" | "assistant" | "tool" | "function"
        ) {
            message.role = "assistant".to_owned();
        }
    }
    transcode(&messages).map_err(internal)
}
