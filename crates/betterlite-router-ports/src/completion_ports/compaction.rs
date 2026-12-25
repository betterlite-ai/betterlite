use std::convert::Infallible;
use std::future::{Future, ready};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_anthropic::native_compaction::anthropic::ModelInfoLookup;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::compaction_executor::CompactionExecutor;
use betterlite_router::compaction_history::contracts::{ModelLimits, Surface};
use betterlite_router::compaction_state::initialize_compaction_state;
use betterlite_router::deployment_model_info::discovery::CatalogSnapshot;
use betterlite_router::deployment_model_info::router_info::{
    SuppliedDeployment, get_router_model_info,
};
use betterlite_router::router_compaction::arming::surface_for_call;
use betterlite_router::router_compaction::armings::Armings;
use betterlite_router::router_compaction::port::{
    CompactionPort, CompactorDeployment, SummaryDispatch,
};
use betterlite_router::static_eligibility::tokens::{
    TokenCounter, TokenPayload, count_request_tokens,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::{CallCompaction, Compaction};
use futures_util::FutureExt as _;
use tokio::sync::OnceCell;

use self::error::CompactionPortError;
use self::handle::CallHandle;
use super::errors::{list, text};
use super::routing::ToolCallViews;
use super::routing_helpers::group_deployments;
use crate::proxy_router::model_info::{InstalledRouter, RouterModelInfoLookup as _};
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::RouterSource;

pub mod error;
mod handle;
pub mod summary;

// B336's compact_to_fit for RouterCompletion's attempts: begin hands each routed call its own compaction state.
#[derive(Clone)]
pub struct CompactionAdapter {
    pub source: Arc<dyn RouterSource>,
    pub tool_calls: Arc<dyn ToolCallViews>,
    pub tokens: Arc<dyn TokenCounter + Send + Sync>,
    pub armings: Arc<Armings>,
    pub turn_off_message_logging: bool,
    pub enable_pre_call_checks: bool,
    pub summary: Arc<dyn SummaryDispatch<Error = CompactionPortError>>,
}

// litellm.supports_anthropic_compaction: get_model_info over the router's cost map, where only an explicit true counts
pub(super) struct RouterFlags<'router> {
    pub(super) router: &'router ProxyRouter,
}

impl ModelInfoLookup for RouterFlags<'_> {
    type Error = Infallible;

    fn supports_anthropic_compaction(
        &self,
        model: &str,
        custom_llm_provider: &str,
    ) -> impl Future<Output = Result<Option<bool>, Infallible>> + Send {
        let info = self.router.model_info(model, Some(custom_llm_provider));
        let flag = info.map(|fields| {
            matches!(
                fields.get("supports_anthropic_compaction"),
                Some(Json::Bool(true))
            )
        });
        ready(Ok(flag))
    }
}

pub(super) struct RouterPort<'router> {
    pub(super) router: &'router ProxyRouter,
    pub(super) flags: RouterFlags<'router>,
    pub(super) tokens: &'router (dyn TokenCounter + Send + Sync),
    pub(super) tool_calls: Arc<DualLocalCache>,
}

#[must_use]
pub(super) fn deployment_limits(
    router: &ProxyRouter,
    model_info: &JsonObject,
    litellm_params: &JsonObject,
    received_model_name: &str,
) -> ModelLimits {
    let loaded = router.lookup.model_cost.load();
    let installed = InstalledRouter::new(router, &loaded);
    let catalog = CatalogSnapshot {
        catalog: &installed.snapshot,
    };
    let supplied = SuppliedDeployment {
        model_info,
        litellm_params: Some(litellm_params),
    };
    let mut keys = ModelCostKeys::default();
    let metadata = installed.metadata(&catalog);
    let read = get_router_model_info(
        &metadata,
        Some(supplied),
        received_model_name,
        None,
        &mut keys,
    );
    let info = match read.now_or_never() {
        Some(Ok(info)) => info,
        Some(Err(_)) | None => None,
    };
    // a deployment the cost map does not map still declares its own window, as LiteLLM's deployment registration keeps it
    let source = info.as_ref().unwrap_or(model_info);
    let field = |key: &str| match source.get(key)? {
        Json::Number(number) => number.as_i64(),
        Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => None,
    };
    ModelLimits {
        max_input_tokens: field("max_input_tokens"),
        max_output_tokens: field("max_output_tokens"),
    }
}

#[async_trait]
impl<'router> CompactionPort for RouterPort<'router> {
    type Error = CompactionPortError;
    type Lookup = RouterFlags<'router>;

    fn lookup(&self) -> &RouterFlags<'router> {
        &self.flags
    }

    fn deployments(&self, model_name: &str, received_model_name: &str) -> Vec<CompactorDeployment> {
        let snapshot = self.router.catalog_snapshot();
        let rows = group_deployments(&snapshot, model_name);
        rows.into_iter()
            .map(|spec| CompactorDeployment {
                limits: deployment_limits(
                    self.router,
                    &spec.model_info,
                    &spec.litellm_params,
                    received_model_name,
                ),
                litellm_params: spec.litellm_params,
            })
            .collect()
    }

    async fn count(&self, payload: &RequestMap) -> Result<i64, CompactionPortError> {
        let messages = payload.get("messages").and_then(|value| {
            if let Json::List(items) = value {
                Some(items.as_slice())
            } else {
                None
            }
        });
        let tools = list(payload, "tools");
        let request = TokenPayload {
            messages,
            input: payload
                .get("input")
                .filter(|value| !matches!(value, Json::Null)),
            instructions: text(payload, "instructions"),
            system: payload.get("system"),
            tools: &tools,
            tool_calls: &self.tool_calls,
        };
        let counted = count_request_tokens(&request, self.tokens)
            .await
            .map_err(CompactionPortError::Count)?;
        Ok(i64::try_from(counted).unwrap_or(i64::MAX))
    }
}

const CHAT_SURFACE: &str = "chat";

impl CompactionAdapter {
    // LiteLLM's initialize_compaction_state: a call whose surface has no compaction keeps no state
    #[must_use]
    pub fn begin_with(
        &self,
        surface: &str,
        executor: Option<Arc<dyn CompactionExecutor>>,
    ) -> Arc<dyn CallCompaction> {
        let known = if surface == CHAT_SURFACE {
            Some(Surface::Chat)
        } else {
            surface_for_call(surface)
        };
        Arc::new(CallHandle {
            adapter: self.clone(),
            surface: known,
            state: known.map(|found| initialize_compaction_state(None, found)),
            view: OnceCell::new(),
            executor,
        })
    }
}

impl Compaction for CompactionAdapter {
    // a router call outside a client request's scope has no loopback executor, so its summary goes back through the router
    fn begin(&self, surface: &str) -> Arc<dyn CallCompaction> {
        self.begin_with(surface, None)
    }
}
