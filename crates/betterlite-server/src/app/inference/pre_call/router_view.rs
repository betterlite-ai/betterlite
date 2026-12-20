use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_errors::conversion::other_message_exception;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::entity_model_access::error::EntityModelAccessError;
use betterlite_auth::entity_model_access::resolved::{ResolvedDeps, can_key_call_resolved_model};
use betterlite_config::sections::fallback_plans::chains::{FallbackChainEntry, FallbackTarget};
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::resolution::CatalogTables;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::fallback_plans::chains::{ProviderNames, get_fallback_model_group};
use tokio_util::task::TaskTracker;

use super::key::StepKey;
use crate::api::file_content_route::catalog::ConfigCatalog;
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::ports::RouterView;
use crate::proxy_router::router::ProxyRouter;
use crate::state::ServerState;
use crate::state::entity_model_access::content::production_rule;

// shared.router (B8611), else the router the loaded config builds, since LiteLLM's load_config always builds one
pub(super) struct ProxyRouterView {
    pub(super) state: Arc<ServerState>,
    pub(super) standby: Option<Arc<ProxyRouter>>,
    pub(super) tables: Arc<CatalogTables>,
    pub(super) catalog: Arc<ConfigCatalog>,
    pub(super) tasks: TaskTracker,
}

#[async_trait]
impl RouterView<StepKey> for ProxyRouterView {
    fn resolved_models(&self, model: &str, team_id: Option<&str>) -> Vec<String> {
        let Some(router) = self
            .state
            .shared
            .router
            .get()
            .or_else(|| self.standby.clone())
        else {
            return Vec::new();
        };
        let snapshot = router.catalog_snapshot();
        router
            .catalog_queries(&snapshot)
            .resolved_litellm_models(model, team_id)
            .inspect_err(|error| tracing::debug!(%error, "the model group lists no litellm models"))
            .unwrap_or_default()
    }

    // the proxy router holds no request read batch to declare a prefetch on, which LiteLLM treats as a free miss
    fn arm_prefetch(&self, _model: &str, _data: &JsonMap) {}

    async fn fallbacks(&self) -> Option<Vec<JsonValue>> {
        let router = self
            .state
            .shared
            .router
            .get()
            .or_else(|| self.standby.clone())?;
        let mut listed = Vec::with_capacity(router.settings.fallbacks.len());
        for entry in &router.settings.fallbacks {
            listed.push(serde_json::to_value(entry).ok()?);
        }
        Some(listed)
    }

    // get_fallback_model_group: the requested group's own entry first, else the generic `*` entry
    async fn fallback_models(&self, model: &str, fallbacks: &[JsonValue]) -> Option<Vec<String>> {
        let chain: Vec<FallbackChainEntry> = fallbacks
            .iter()
            .filter_map(|entry| serde_json::from_value(entry.clone()).ok())
            .collect();
        let router = self
            .state
            .shared
            .router
            .get()
            .or_else(|| self.standby.clone());
        let resolution = router
            .as_ref()
            .map_or_else(|| self.tables.context(), |held| held.lookup.resolution());
        let names = ProviderNames {
            catalog: resolution.catalog,
            known_model_names: resolution.known_model_names,
            custom_providers: resolution.custom_providers,
            environment: resolution.environment,
            registry: &resolution.registry,
        };
        let matched = get_fallback_model_group(&chain, model, &names)?;
        let models = matched.targets.into_iter().map(|target| match target {
            FallbackTarget::Model(name) => name.clone(),
            FallbackTarget::Parameters(parameters) => parameters.model.clone(),
        });
        Some(models.collect())
    }

    // can_key_call_resolved_model over the config's deployments and group aliases, before the alias target is written
    async fn authorize_alias(&self, target: &str, key: &StepKey) -> Result<(), PreCallFailure> {
        let catalog = Some(self.catalog.as_ref());
        let rule = production_rule(&self.state, &key.auth, &self.tasks, catalog)
            .map_err(PreCallFailure::Proxy)?;
        let context = ModelAccessContext {
            view: rule.view.as_deref(),
            global_model_aliases: &rule.global_model_aliases,
            compaction: None,
            provider: rule
                .provider
                .as_deref()
                .unwrap_or(&UnresolvedProviderInference),
            max_recurse_depth: self.state.auth_model_patterns.max_recurse_depth,
        };
        let admission = rule.member_checks.admission(&context);
        let deps = ResolvedDeps {
            teams: rule.teams.as_deref(),
            projects: rule.projects.as_deref(),
            admission: Some(&admission),
            now: (rule.now)(),
        };
        let requested = RequestedModels::One(target.to_owned());
        can_key_call_resolved_model(&requested, &key.auth, &context, &deps)
            .await
            .map_err(|error| {
                PreCallFailure::Proxy(Box::new(match error {
                    EntityModelAccessError::Denied(denial) => denial.as_proxy_exception().clone(),
                    other @ (EntityModelAccessError::RecurseDepth { .. }
                    | EntityModelAccessError::Member(_)
                    | EntityModelAccessError::Project(_)
                    | EntityModelAccessError::TeamRow(_)) => {
                        other_message_exception(&other.to_string())
                    }
                }))
            })
    }
}
