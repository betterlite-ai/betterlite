pub mod cache_host;
mod complexity;
mod compression;
pub mod error;
pub(crate) mod feedback;
mod messages;
pub(super) mod resources;

mod tests;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_limit_inputs::account::account_limits;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_intake::parse_turn_off_message_logging;
use betterlite_core::api::request_metadata_safety::metadata::metadata_name_from_data;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_error::error::ErrorClass;
use betterlite_logging::logging_privacy::PrivacyContext;
use betterlite_models::decisions::Json;
use betterlite_prompts::message_content::Message;
use betterlite_router::automatic_router_pipeline::error::HookError;
use betterlite_router::automatic_router_pipeline::seams::{CompactionArm, HookPorts};
use betterlite_router::automatic_router_pipeline::{HookCall, PreRouting};
use betterlite_router::cache_cost_routing::PreRoutingResponse;
use betterlite_router::compaction_history::contracts::Surface;
use betterlite_router::complexity_pipeline::turn::Semantic;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::pre_routing_registry::Snapshot;
use betterlite_router::pre_routing_registry::bindings::Bindings;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::routing_plugins::PluginMessages;
use betterlite_router::routing_plugins::pipeline::run_routing_plugins;
use betterlite_router::semantic_router::service::{AutoRouter, RouteEmbedder};
use betterlite_router::strategy_registration::{
    complexity::ComplexityStrategy, registry::Registries,
};
use betterlite_router_ports::completion_ports::routing::eligibility::DeploymentHealth;
use betterlite_sdk::router_completion::ports::CallCompaction;
use rand::Rng;
use tokio::time::Instant;

use self::error::{failure, internal};
use self::messages::caller_request;
use crate::app::inference::router_calls::route_embedder::RouterRouteEmbedder;
use crate::proxy_router::router::ProxyRouter;
use crate::routes::router_preview_validation::{Check, check};
use crate::routing::semantic_router::decide;
use crate::routing::strategy_registration::LiveStrategies;
use crate::state::ServerState;

pub struct ServerHook<'call> {
    pub state: &'call Arc<ServerState>,
    pub router: &'call Arc<ProxyRouter>,
    pub caller: Option<&'call UserAPIKeyAuth>,
    pub eligibility: &'call dyn DeploymentHealth,
    pub surface: Surface,
    pub compaction: Option<&'call dyn CallCompaction>,
    pub model_hop_armed: bool,
    pub deadline: Instant,
    pub on_decision: Option<&'call (dyn Fn() + Sync)>,
}

struct Attempt<'call> {
    service: &'call ServerHook<'call>,
    live: &'call LiveStrategies,
    snapshot: Snapshot<RouterRouteEmbedder>,
    privacy: PrivacyContext,
    random: Mutex<Option<&'call mut (dyn Rng + Send)>>,
}

fn session_bindings(live: &LiveStrategies) -> Result<Bindings<'_>, ErrorClass> {
    let local = live.bindings.as_ref().map_err(internal)?;
    Ok(live
        .claims
        .as_ref()
        .and_then(|claims| claims.shared.as_ref())
        .map_or(Bindings::Local(local), Bindings::Redis))
}

impl ServerHook<'_> {
    fn attempt<'call>(
        &'call self,
        live: &'call LiveStrategies,
        strategies: Arc<Registries<RouterRouteEmbedder>>,
        random: &'call mut (dyn Rng + Send),
    ) -> Attempt<'call> {
        let shared = &self.state.shared;
        let sections = &self.state.config.sections;
        let snapshot = Snapshot {
            strategies,
            catalog: self.router.catalog_snapshot(),
            aliases: self.router.indexes_snapshot().aliases.clone(),
            settings: sections.tag_routing.clone(),
        };
        let disabled = shared.config_sync.runtime_overrides.current(
            "turn_off_message_logging",
            &sections.logging_privacy.turn_off_message_logging,
            |value| parse_turn_off_message_logging(value, &shared.environment),
        );
        Attempt {
            service: self,
            random: Mutex::new(Some(random)),
            snapshot,
            live,
            privacy: PrivacyContext {
                message_logging_disabled: disabled,
            },
        }
    }

    pub async fn hook(
        &self,
        call: HookCall<'_>,
        arm: Option<&dyn CompactionArm>,
        random: &mut (dyn Rng + Send),
    ) -> Result<Option<PreRoutingResponse>, HookError> {
        let shared = &self.state.shared;
        let live = shared
            .strategies
            .get()
            .ok_or_else(|| internal("strategy registration missing"))?;
        let bindings = session_bindings(live)?;
        let attempt = self.attempt(live, live.registration.published.load_full(), random);
        PreRouting {
            snapshot: &attempt.snapshot,
            bindings: &bindings,
            ports: &attempt,
            global_redaction: attempt.privacy.message_logging_disabled,
            on_decision: self.on_decision,
        }
        .hook(call, arm)
        .await
    }
}

#[async_trait]
impl HookPorts<RouterRouteEmbedder> for Attempt<'_> {
    async fn run_plugins(&self, model: &str, call: &mut HookCall<'_>) -> Result<(), ErrorClass> {
        let router = self.service.router;
        if router.routing_plugins.is_empty() {
            return Ok(());
        }
        let candidates = router
            .catalog_queries(&self.snapshot.catalog, &router.indexes_snapshot())
            .resolved_litellm_models(model, None)
            .map_err(internal)?;
        let structured = messages::resolve(self.service, call).await?;
        let messages = PluginMessages {
            raw_messages: transcode(call.messages.unwrap_or_default()).map_err(internal)?,
            structured_messages: transcode(&structured).map_err(internal)?,
        };
        let metadata = routing_metadata(call.request_kwargs)?;
        run_routing_plugins(&router.routing_plugins, candidates, messages, metadata)
            .await
            .map_err(internal)?;
        Ok(())
    }

    async fn authorize(
        &self,
        marker: Option<&DeploymentSpec>,
        _kwargs: &JsonMap,
    ) -> Result<(), ErrorClass> {
        let Some(selected) = marker
            .filter(|row| row.model_info.get("member_auto_router") == Some(&Json::Bool(true)))
        else {
            return Ok(());
        };
        let identity = match self.service.caller {
            Some(auth) => trusted(auth, JsonMap::new())?,
            None => JsonMap::new(),
        };
        check(
            self.service.state,
            Check::Inference(&selected.to_json(), &identity),
        )
        .await
        .map_err(|error| failure(error.rejection().status.as_u16(), error.to_string()))
    }

    async fn routing_messages(
        &self,
        model: &str,
        call: &HookCall<'_>,
    ) -> Result<Option<Vec<Message>>, ErrorClass> {
        compression::routing(self, model, call).await
    }

    async fn semantic(
        &self,
        router: &AutoRouter<RouterRouteEmbedder>,
        call: HookCall<'_>,
    ) -> Result<Option<PreRoutingResponse>, ErrorClass> {
        semantic_response(self.service, router, &call, self.privacy).await
    }

    async fn complexity(
        &self,
        strategy: &ComplexityStrategy,
        marker: Option<&DeploymentSpec>,
        call: HookCall<'_>,
    ) -> Result<Option<PreRoutingResponse>, ErrorClass> {
        let cached = resources::registered(self, strategy)?;
        let derived = complexity::Derived {
            semantic: cached
                .keywords
                .as_ref()
                .map(|index| -> &dyn Semantic { index }),
            baseline: cached.baseline(self, strategy).await,
        };
        complexity::route(self, strategy, marker, call, derived).await
    }
}

fn trusted(auth: &UserAPIKeyAuth, mut kwargs: JsonMap) -> Result<JsonMap, ErrorClass> {
    let metadata = routing_metadata(&mut kwargs)?;
    let mut fields: JsonMap = transcode(auth).map_err(internal)?;
    fields.retain(|_, value| !matches!(value, Json::Null));
    metadata.insert("user_api_key_auth".to_owned(), Json::Object(fields));
    let hash = account_limits(auth)
        .hashed_api_key
        .map_or(Json::Null, |value| Json::Text(value.to_owned()));
    metadata.insert("user_api_key_hash".to_owned(), hash);
    Ok(kwargs)
}

fn routing_metadata(kwargs: &mut JsonMap) -> Result<&mut JsonMap, ErrorClass> {
    let name = metadata_name_from_data(kwargs).as_str();
    let slot = kwargs
        .entry(name.to_owned())
        .or_insert_with(|| Json::Object(JsonMap::new()));
    let Json::Object(metadata) = slot else {
        return Err(failure(400, "invalid routing metadata".to_owned()));
    };
    Ok(metadata)
}

async fn semantic_response<E>(
    service: &ServerHook<'_>,
    router: &AutoRouter<E>,
    call: &HookCall<'_>,
    privacy: PrivacyContext,
) -> Result<Option<PreRoutingResponse>, ErrorClass>
where
    E: RouteEmbedder + 'static,
{
    let messages = messages::resolve(service, call).await?;
    let chosen = decide(
        router,
        (call.messages.is_some() || !messages.is_empty()).then_some(messages.as_slice()),
        &caller_request(call.request_kwargs),
        privacy,
    )
    .await
    .map_err(internal)?;
    Ok(chosen.map(|decision| PreRoutingResponse {
        model: decision.model,
        messages: call.messages.map(<[Message]>::to_vec),
        routing_decision: None,
        session_affinity_ttl_seconds: None,
        litellm_params: None,
    }))
}
