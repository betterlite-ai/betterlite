use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::cooldown_policy::direct::SetCooldown;
use betterlite_router::deployment_catalog::lookup::CatalogResolver;
use betterlite_router::deployment_catalog::types::{Authority, CandidateView, CatalogLookupError};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::fallback_attempts::metadata::request_metadata;
use betterlite_router::fallback_categories::contracts::{
    ContentPolicyResponse, FallbackChain, FallbackTarget as PolicyTarget,
};
use betterlite_router::fallback_categories::gates::raises_content_policy_error;
use betterlite_router::fallback_plans::groups::fallback_lookup_groups;
use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;
use betterlite_router::router_core::pipeline::{self, StrategyRoute};
use betterlite_router::router_core::route::{
    PromptInputs, RouteContext, RoutePolicy, RouteRequest,
};
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::router_predicates::params::ParamSupport;
use betterlite_router::routing_timeouts::seconds::Seconds;
use betterlite_router::static_eligibility::optional::{DeploymentPreCallCheck, PreCallChecks};
use betterlite_router::static_eligibility::request::RequestFacts;
use betterlite_router::static_eligibility::tokens::{
    TokenCounter, TokenLimits, TokenPayload, count_for_pre_call_checks,
};
use betterlite_router::strategy_dispatch::groups::{RoutingGroups, RoutingScope};
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router::strategy_dispatch::types::StrategyOverride;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::Routing;
use betterlite_sdk::router_completion::types::{Deployment, RouterError, Selection};
use futures_util::FutureExt as _;
use rand::SeedableRng as _;
use rand::rngs::StdRng;

use super::errors::{
    RETRY_SKIPPED, current, deployment_spec, err, integer_field, list, sdk_deployment, text,
};
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::RouterSource;

// Everything B016's selection, B364's pre-call checks and B399's response gate need from the server.
pub struct RoutingConfig {
    pub services: Arc<dyn RouteServices>,
    pub limits: Arc<dyn TokenLimits + Send + Sync>,
    pub params: Arc<dyn ParamSupport + Send + Sync>,
    pub strategy: RoutingStrategy,
    pub enable_pre_call_checks: bool,
    pub drop_params: bool,
    pub checks: Vec<Arc<dyn DeploymentPreCallCheck>>,
    pub cooldown: Arc<dyn SetCooldown>,
    pub cooldown_time: Seconds,
    pub content_policy_fallbacks: Json,
    pub fallback_groups: Vec<String>,
    pub tool_calls: Arc<DualLocalCache>,
    pub tokens: Arc<dyn TokenCounter + Send + Sync>,
}

pub struct RoutingAdapter {
    source: Arc<dyn RouterSource>,
    config: Arc<RoutingConfig>,
}

enum ChainState {
    Absent,
    Unresolved,
    Resolved(Vec<PolicyTarget>),
}

impl RoutingAdapter {
    #[must_use]
    pub fn new(source: Arc<dyn RouterSource>, config: Arc<RoutingConfig>) -> Self {
        Self { source, config }
    }

    fn group_deployments(snapshot: &DeploymentCatalog, model: &str) -> Vec<DeploymentSpec> {
        snapshot
            .name_index
            .get(model)
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| snapshot.models.get(*row).cloned())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn checks(
        &self,
        deployment: &Deployment,
    ) -> Result<(DeploymentSpec, Vec<&dyn DeploymentPreCallCheck>), RouterError> {
        let spec = deployment_spec(deployment)?;
        let checks = self.config.checks.iter().map(Arc::as_ref).collect();
        Ok((spec, checks))
    }

    fn chain_state(&self, model: &str, request: &RequestMap) -> ChainState {
        let configured = match request.get("content_policy_fallbacks") {
            Some(value) => value.clone(),
            None => self.config.content_policy_fallbacks.clone(),
        };
        if matches!(configured, Json::Null) {
            return ChainState::Absent;
        }
        let metadata = request_metadata(request);
        let groups = fallback_lookup_groups(&metadata, Some(model));
        let mut found = Vec::new();
        for group in groups {
            found = chain_models(&configured, group);
            if !found.is_empty() {
                break;
            }
        }
        if found.is_empty() {
            return ChainState::Unresolved;
        }
        let targets = found
            .into_iter()
            .map(|model| PolicyTarget {
                model,
                target_order: None,
                excluded_deployment_ids: Vec::new(),
            })
            .collect();
        ChainState::Resolved(targets)
    }
}

fn push_target(value: &Json, out: &mut Vec<String>) {
    match value {
        Json::Text(model) => out.push(model.clone()),
        Json::Object(fields) => {
            if let Some(Json::Text(model)) = fields.get("model") {
                out.push(model.clone());
            }
        }
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) => {}
    }
}

fn push_targets(value: &Json, out: &mut Vec<String>) {
    if let Json::List(items) = value {
        for item in items {
            push_target(item, out);
        }
    } else {
        push_target(value, out);
    }
}

fn push_group(entries: &JsonObject, group: &str, out: &mut Vec<String>) {
    if let Some(value) = entries.get(group) {
        push_targets(value, out);
    }
    if group != "*"
        && let Some(value) = entries.get("*")
    {
        push_targets(value, out);
    }
}

fn chain_models(chain: &Json, group: &str) -> Vec<String> {
    let mut out = Vec::new();
    match chain {
        Json::Null => {}
        Json::Object(entries) => push_group(entries, group, &mut out),
        Json::List(entries) => {
            for entry in entries {
                match entry {
                    Json::Object(fields) if matches!(fields.get("model"), Some(Json::Text(_))) => {
                        push_target(entry, &mut out);
                    }
                    Json::Object(fields) => push_group(fields, group, &mut out),
                    other => push_target(other, &mut out),
                }
            }
        }
        other @ (Json::Bool(_) | Json::Number(_) | Json::Text(_)) => push_target(other, &mut out),
    }
    out
}

struct RoutingView<'router> {
    router: &'router ProxyRouter,
}

impl CandidateView for RoutingView<'_> {
    fn routing_group(&self, _model: &str, _team_id: Option<&str>) -> Option<Vec<DeploymentSpec>> {
        None
    }

    fn filter_access_groups(
        &self,
        _model: &str,
        deployments: Vec<DeploymentSpec>,
        _team_id: Option<&str>,
    ) -> Vec<DeploymentSpec> {
        deployments
    }

    fn filter_reserved(
        &self,
        deployments: Vec<DeploymentSpec>,
        _team_id: Option<&str>,
    ) -> Result<Vec<DeploymentSpec>, CatalogLookupError> {
        Ok(deployments)
    }

    fn default_fallback(&self) -> Option<String> {
        None
    }

    fn inferred_provider(&self, model: &str) -> Option<String> {
        (self.router.inferred)(model)
    }
}

fn resolved_aliases(aliases: &AliasMap) -> BTreeMap<String, String> {
    aliases
        .iter()
        .filter_map(|(name, target)| {
            target
                .resolved()
                .map(|resolved| (name.clone(), resolved.to_owned()))
        })
        .collect()
}

fn facts_for(selection: &Selection<'_>, request: &RequestMap) -> RequestFacts {
    let messages = if let Json::List(items) = selection.1 {
        Some(items.clone())
    } else {
        None
    };
    RequestFacts {
        messages,
        input: request.get("input").cloned(),
        instructions: text(request, "instructions").map(str::to_owned),
        system: request.get("system").cloned(),
        tools: list(request, "tools"),
        response_format: request.contains_key("response_format"),
        target_order: integer_field(request, "_target_order"),
        input_token_count: None,
        compaction_pending: false,
    }
}

fn skipped_ids(request: &RequestMap) -> Vec<String> {
    if let Some(Json::List(items)) = request.get(RETRY_SKIPPED) {
        items
            .iter()
            .filter_map(|item| {
                if let Json::Text(id) = item {
                    Some(id.clone())
                } else {
                    None
                }
            })
            .collect()
    } else {
        Vec::new()
    }
}

fn first_choice(response: &Json) -> (bool, Option<&str>) {
    let choices = if let Json::Object(fields) = response {
        if let Some(Json::List(items)) = fields.get("choices") {
            Some(items)
        } else {
            None
        }
    } else {
        None
    };
    let Some(choices) = choices else {
        return (false, None);
    };
    let reason = choices.first().and_then(|choice| {
        if let Json::Object(entry) = choice {
            if let Some(Json::Text(reason)) = entry.get("finish_reason") {
                Some(reason.as_str())
            } else {
                None
            }
        } else {
            None
        }
    });
    (!choices.is_empty(), reason)
}

#[async_trait]
impl Routing for RoutingAdapter {
    async fn select(&self, selection: &Selection<'_>) -> Result<Deployment, RouterError> {
        let router = current(self.source.as_ref())?;
        let snapshot = router.catalog_snapshot();
        let request = selection.3;
        let mut facts = facts_for(selection, request);
        let limits: &(dyn TokenLimits + Sync) = self.config.limits.as_ref();
        let params: &(dyn ParamSupport + Sync) = self.config.params.as_ref();
        if self.config.enable_pre_call_checks {
            let deployments = Self::group_deployments(&snapshot, selection.0);
            let payload = TokenPayload {
                messages: facts.messages.as_deref(),
                input: facts.input.as_ref(),
                instructions: facts.instructions.as_deref(),
                system: facts.system.as_ref(),
                tools: &facts.tools,
                tool_calls: self.config.tool_calls.as_ref(),
            };
            facts.input_token_count = count_for_pre_call_checks(
                selection.0,
                &deployments,
                &payload,
                limits,
                self.config.tokens.as_ref(),
            )
            .await;
        }
        let skipped = skipped_ids(request);
        let route_request = RouteRequest {
            model: selection.0,
            facts: &facts,
            authority: Authority::default(),
            environment: None,
            specific_deployment: selection.2.is_some(),
            affinity_pinned: false,
            excluded_deployment_ids: &[],
            retry_skipped_deployment_ids: &skipped,
        };
        let aliases = resolved_aliases(&router.aliases);
        let model_alias = BTreeMap::new();
        let view = RoutingView {
            router: router.as_ref(),
        };
        let resolver = CatalogResolver {
            catalog: &snapshot,
            model_group_alias: &aliases,
            model_alias_map: &model_alias,
            view: &view,
        };
        let mut dispatch = StrategyDispatch::new(self.config.strategy, None).map_err(err)?;
        let groups = RoutingGroups::default();
        let shadowing = BTreeSet::new();
        let mut strategy_route = StrategyRoute {
            dispatch: &mut dispatch,
            override_strategy: StrategyOverride::Absent,
            scope: RoutingScope {
                groups: &groups,
                shadowing: &shadowing,
            },
        };
        let policy = RoutePolicy {
            enable_pre_call_checks: self.config.enable_pre_call_checks,
            drop_params: self.config.drop_params,
            prompt: PromptInputs::default(),
        };
        let context = RouteContext {
            request: &route_request,
            services: self.config.services.as_ref(),
            limits,
            params,
            policy,
            clients: None,
        };
        let resolved = pipeline::prepare(&resolver, &context, &mut strategy_route).map_err(err)?;
        let mut random = StdRng::from_os_rng();
        let attempt = pipeline::route(&context, &mut dispatch, resolved, &mut random)
            .await
            .map_err(err)?;
        Ok(sdk_deployment(&attempt.deployment))
    }

    async fn select_sync(&self, selection: &Selection<'_>) -> Result<Deployment, RouterError> {
        if let Some(result) = Box::pin(self.select(selection)).now_or_never() {
            result
        } else {
            Err(RouterError::from(
                "the router selection did not finish synchronously",
            ))
        }
    }

    fn model_names_contains(&self, model: &str) -> bool {
        current(self.source.as_ref())
            .is_ok_and(|router| router.catalog_snapshot().model_names.contains(model))
    }

    fn has_model_id(&self, model: &str) -> bool {
        current(self.source.as_ref())
            .is_ok_and(|router| router.catalog_snapshot().id_index.contains_key(model))
    }

    async fn check(
        &self,
        deployment: &Deployment,
        _request: &RequestMap,
    ) -> Result<(), RouterError> {
        let router = current(self.source.as_ref())?;
        let (spec, checks) = self.checks(deployment)?;
        let snapshot = router.catalog_snapshot();
        let lookup = CatalogLookup {
            catalog: &snapshot,
            model_group_alias: &router.aliases,
            routing_groups: &router.routing_groups,
            inferred_provider: router.inferred.as_ref(),
        };
        let pre_call = PreCallChecks {
            deployment: &spec,
            checks: &checks,
        };
        pre_call
            .run_async(
                self.config.cooldown.as_ref(),
                &lookup,
                self.config.cooldown_time,
            )
            .await
            .map_err(err)
    }

    async fn check_sync(
        &self,
        deployment: &Deployment,
        _request: &RequestMap,
    ) -> Result<(), RouterError> {
        let _router = current(self.source.as_ref())?;
        let (spec, checks) = self.checks(deployment)?;
        PreCallChecks {
            deployment: &spec,
            checks: &checks,
        }
        .run()
        .map_err(err)
    }

    fn blocks(&self, model: &str, response: &Json, request: &RequestMap) -> bool {
        if current(self.source.as_ref()).is_err() {
            return false;
        }
        let (has_choices, first_reason) = first_choice(response);
        let state = self.chain_state(model, request);
        let chain = match &state {
            ChainState::Absent => FallbackChain::Absent,
            ChainState::Unresolved => FallbackChain::Unresolved,
            ChainState::Resolved(targets) => FallbackChain::Resolved {
                targets: targets.as_slice(),
                has_unattempted: true,
            },
        };
        let groups: Vec<&str> = self
            .config
            .fallback_groups
            .iter()
            .map(String::as_str)
            .collect();
        raises_content_policy_error(
            &ContentPolicyResponse {
                has_choices,
                first_finish_reason: first_reason,
            },
            &chain,
            &groups,
        )
    }
}
