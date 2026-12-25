use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_logging::logging_privacy::PrivacyContext;
use betterlite_models::decisions::Json;
use betterlite_router::compaction_executor::CompactionExecutor;
use betterlite_router::compaction_history::contracts::Surface;
use betterlite_router::compaction_history::prefix::CachedPrefix;
use betterlite_router::compaction_state::{SharedCompactionState, compaction_pending};
use betterlite_router::router_compaction::RouterCompaction;
use betterlite_router::router_compaction::arming::{
    Arming, Escalation, arm_compaction, reject_recursive_compactor,
};
use betterlite_router::router_compaction::error::RouterCompactionError;
use betterlite_router::router_compaction::port::{CompactionCall, Summarizing, Target};
use betterlite_router::router_compaction::summary::Summary;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::CallCompaction;
use betterlite_sdk::router_completion::types::{Deployment, RouterError};
use tokio::sync::OnceCell;

use super::error::{CompactionPortError, router_error};
use super::{CompactionAdapter, RouterFlags, RouterPort, deployment_limits};
use crate::completion_ports::errors::text;
use crate::proxy_router::router::ProxyRouter;

// LiteLLM's one _context_compaction_state per routed call, which every attempt of the call shares
pub(super) struct CallHandle {
    pub(super) adapter: CompactionAdapter,
    pub(super) surface: Option<Surface>,
    pub(super) state: Option<SharedCompactionState<Summary<CompactionPortError>>>,
    // the view of the caller the first selection carried, for every later count and prefix
    pub(super) view: OnceCell<Arc<DualLocalCache>>,
    // the client request's loopback executor, which sends the summary through the proxy's own app; None sends it back through the router
    pub(super) executor: Option<Arc<dyn CompactionExecutor>>,
}

impl CallHandle {
    fn caller_view(&self) -> Arc<DualLocalCache> {
        self.view
            .get()
            .map_or_else(|| self.adapter.tool_calls.view(None), Arc::clone)
    }

    fn remember_view(&self, caller: Option<&UserAPIKeyAuth>) {
        if self.view.get().is_none() {
            let found = self.adapter.tool_calls.view(caller);
            drop(self.view.set(found));
        }
    }

    fn arming_for(
        &self,
        router: &ProxyRouter,
        group: &str,
    ) -> Result<(Arming<'_>, bool), RouterError> {
        let aliases: BTreeMap<String, String> = router.model_group_aliases().into_iter().collect();
        let registered = aliases.get(group).map_or(group, String::as_str);
        let mut arming = Arming {
            config: None,
            candidates: Vec::new(),
            parent_model: None,
        };
        let Some(found) = self.adapter.armings.rows.get(registered) else {
            return Ok((arming, false));
        };
        reject_recursive_compactor(registered)
            .map_err(|error| router_error(&RouterCompactionError::Compaction(error), registered))?;
        arming.parent_model = Some(group.to_owned());
        if let Some(steps) = found.complexity.as_ref() {
            arming.config = Some(&steps.compaction);
            arming.candidates.clone_from(&steps.candidates);
        }
        let escalating = found
            .complexity
            .as_ref()
            .is_some_and(|steps| steps.escalation);
        Ok((arming, escalating))
    }

    fn port<'router>(&'router self, router: &'router ProxyRouter) -> RouterPort<'router> {
        RouterPort {
            router,
            flags: RouterFlags { router },
            tokens: self.adapter.tokens.as_ref(),
            tool_calls: self.caller_view(),
        }
    }
}

const fn message_items(messages: &Json) -> Option<&[Json]> {
    match messages {
        Json::List(items) => Some(items.as_slice()),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_) => None,
    }
}

#[async_trait]
impl CallCompaction for CallHandle {
    // async_pre_routing_hook's arm_compaction: no marker arms None, a complexity marker arms its settings
    async fn arm(
        &self,
        group: &str,
        request: &RequestMap,
        messages: &Json,
        caller: Option<&UserAPIKeyAuth>,
    ) -> Result<(), RouterError> {
        self.remember_view(caller);
        let router = self.adapter.source.current()?;
        let (arming, escalating) = self.arming_for(&router, group)?;
        let port = self.port(&router);
        let prefix = CachedPrefix {
            cache: self.caller_view(),
            limits: ApiLimits::default(),
        };
        let escalation = escalating.then(|| Escalation {
            port: &port,
            prefix: &prefix,
            messages: message_items(messages),
        });
        arm_compaction(self.state.as_ref(), request, arming, escalation)
            .await
            .map_err(|error| router_error(&error, group))
    }

    fn pending(&self, request: &RequestMap) -> bool {
        compaction_pending(self.state.as_ref(), request)
    }

    async fn compact(
        &self,
        deployment: &Deployment,
        request: RequestMap,
    ) -> Result<RequestMap, RouterError> {
        let router = self.adapter.source.current()?;
        let port = self.port(&router);
        let model = text(&request, "model").unwrap_or_default().to_owned();
        let limits = deployment_limits(
            &router,
            &deployment.model_info,
            &deployment.litellm_params,
            &model,
        );
        let prefix = CachedPrefix {
            cache: self.caller_view(),
            limits: ApiLimits::default(),
        };
        let summarizing = self.state.as_ref().map(|state| Summarizing {
            state,
            dispatch: self.adapter.summary.as_ref(),
            executor: self.executor.as_deref(),
            prefix: &prefix,
        });
        let call = CompactionCall {
            port: &port,
            target: Target {
                limits,
                pre_call_checks: self.adapter.enable_pre_call_checks,
            },
            privacy: PrivacyContext::default(),
            summarizing,
        };
        let service = RouterCompaction {
            turn_off_message_logging: self.adapter.turn_off_message_logging,
        };
        service
            .compact_to_fit(&call, request, self.surface)
            .await
            .map_err(|error| router_error(&error, &model))
    }
}
