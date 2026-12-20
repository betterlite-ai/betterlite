use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_error::proxy_exception::openai_error_type_for;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_registry::callback::GuardrailCallback;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::auto_router_compression::routing::{Initialized, ReadThrough};
use betterlite_router::auto_router_compression::{
    Context, Markers, active_compression, arm_pre_call,
};
use betterlite_router::deployment_catalog::types::Authority;
use betterlite_server_base::registry_read_through::lookup::GuardrailLookup;
// ast-grep-ignore: no-long-names - B8231's public lookup has this spelling.
use betterlite_server_base::registry_read_through::lookup::get_guardrail_with_read_through as read_guardrail;
use betterlite_server_base::registry_read_through::{RegistryReadThrough, Resync};

use super::adapters::proxy_exception;
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::ports::CompressionArming;
use crate::proxy_router::handle::RouterHandle;

// The authenticated caller and the runtime handler's all_callbacks snapshot never come from request JSON.
#[derive(Default)]
pub struct RequestGuardrails<'request> {
    pub active: Vec<&'request GuardrailCallback>,
    pub authority: Authority<'request>,
}

// CompressionArming returns unit. Its paired hook checks this result before dispatching callbacks.
pub type ArmingState = Arc<Mutex<Result<Context, PreCallFailure>>>;

pub(super) struct Arming {
    router: Arc<RouterHandle>,
    active: BTreeSet<String>,
    team_id: Option<String>,
    proxy_admin: bool,
    pub(super) context: ArmingState,
}

impl RequestGuardrails<'_> {
    pub(super) fn bind(self, router: Arc<RouterHandle>) -> Arming {
        let active = active_compression(self.active);
        Arming {
            router,
            active,
            team_id: self.authority.team_id.map(str::to_owned),
            proxy_admin: self.authority.proxy_admin,
            context: Arc::new(Mutex::new(Ok(Context::default()))),
        }
    }
}

#[async_trait]
impl CompressionArming for Arming {
    async fn arm(&self, data: &mut JsonMap) {
        let router = self.router.get();
        let catalog = router.as_ref().map(|proxy| proxy.catalog_snapshot());
        let markers = router
            .as_ref()
            .zip(catalog.as_deref())
            .map(|(proxy, snapshot)| Markers {
                catalog: snapshot,
                aliases: proxy.model_group_aliases().into_iter().collect(),
                authority: Authority {
                    team_id: self.team_id.as_deref(),
                    proxy_admin: self.proxy_admin,
                },
            });
        let mut context = Context::default();
        let outcome = arm_pre_call(&mut context, markers.as_ref(), data, self.active.clone())
            .map(|()| context)
            .map_err(|error| {
                PreCallFailure::Proxy(Box::new(proxy_exception(
                    error.to_string(),
                    openai_error_type_for(400),
                    400,
                )))
            });
        *self.context.lock().unwrap_or_else(PoisonError::into_inner) = outcome;
    }
}

type Resolve<'runtime, Guard> = dyn Fn(&GuardrailCallback) -> Option<Arc<Guard>> + Sync + 'runtime;

pub struct RoutingLookup<'runtime, Lookup, Syncer, Guard>
where
    Syncer: Resync,
{
    pub lookup: &'runtime Lookup,
    pub read_through: &'runtime RegistryReadThrough<Syncer>,
    pub resolve: &'runtime Resolve<'runtime, Guard>,
}

impl<Lookup, Syncer, Guard> ReadThrough for RoutingLookup<'_, Lookup, Syncer, Guard>
where
    Lookup: GuardrailLookup,
    Syncer: Resync,
    Guard: GuardrailContract + Send,
{
    type Guard = Guard;

    async fn initialized(&self, name: &str) -> Option<Initialized<Guard>> {
        let callback = read_guardrail(self.lookup, self.read_through, name).await?;
        let guard = (self.resolve)(&callback)?;
        Some(Initialized { callback, guard })
    }
}
