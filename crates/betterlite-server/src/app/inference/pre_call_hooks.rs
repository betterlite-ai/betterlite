mod adapters;
mod budgets;
pub mod compression;
mod merge;
mod retrieval;
mod tests;

use std::borrow::Borrow;
use std::sync::{Arc, Mutex};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_router::auto_router_compression::Context;
use tokio_util::task::TaskTracker;

use self::adapters::ProxyPreCallHooks;
use self::budgets::{TagBudgetChecks, TagReads};
use self::compression::RequestGuardrails;
use self::merge::ModelGuardrailMerge;
use self::retrieval::RetrievalAttach;
use crate::app::spend::cli_writer_store;
use crate::pre_call::key::PreCallKey;
use crate::pre_call::ports::{
    CompressionArming, GuardrailMerge, PreCallHooks, RetrievalPipelines, TagBudgets,
};
use crate::state::ServerState;

pub struct PreCallHookPorts<K: PreCallKey> {
    pub guardrail_merge: Arc<dyn GuardrailMerge>,
    pub compression: Arc<dyn CompressionArming>,
    pub context: Arc<Mutex<Context>>,
    pub hooks: Arc<dyn PreCallHooks<K>>,
    pub tag_budgets: Arc<dyn TagBudgets<K>>,
    pub retrieval: Arc<dyn RetrievalPipelines<K>>,
}

// Bind once per request so concurrent requests cannot inherit one another's suppression decisions.
#[must_use]
pub fn pre_call_hook_ports<K>(
    state: &Arc<ServerState>,
    tasks: &TaskTracker,
    request: RequestGuardrails<'_>,
) -> PreCallHookPorts<K>
where
    K: PreCallKey + Borrow<UserAPIKeyAuth> + 'static,
{
    let shared = &state.shared;
    let central =
        state
            .virtual_key_auth
            .central_ports
            .install(state, || cli_writer_store(state), tasks);
    let reads = central.map(|ports| {
        let collaborators = &ports.collaborators;
        TagReads {
            catalog: Arc::clone(&collaborators.pricing),
            cache: Arc::clone(&collaborators.cache),
            tags: Arc::clone(&collaborators.tags),
            reader: Arc::clone(&collaborators.spend),
            alerts: Arc::clone(&collaborators.tenant_alerts),
        }
    });
    let compression = request.bind(Arc::clone(&shared.router));
    let context = Arc::clone(&compression.context);
    PreCallHookPorts {
        guardrail_merge: Arc::new(ModelGuardrailMerge {
            router: Arc::clone(&shared.router),
        }),
        compression: Arc::new(compression),
        context: Arc::clone(&context),
        hooks: Arc::new(ProxyPreCallHooks {
            context,
            logging: Arc::clone(&shared.proxy_logging),
        }),
        tag_budgets: Arc::new(TagBudgetChecks {
            database: state.auth_tenant_budgets.database,
            reads,
        }),
        // Shared holds no live policy registry handles until B8613, so the attach reads empty ones and attaches nothing
        retrieval: Arc::new(RetrievalAttach {
            views: Arc::clone(&shared.router_views),
            policies: Arc::default(),
            attachments: Arc::default(),
        }),
    }
}
