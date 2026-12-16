use super::ports::files::{KeyModelAccess, ProviderFileRuntime, ProviderFileSource};
use super::ports::inputs::InputTokenCounterPort;
use super::{BatchRateLimiter, BatchShared};
use crate::proxy_logging::v3_limiter::caches::UsageBatchTokenStore;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_enqueued_refund::EnqueuedTokenRefund;
use betterlite_core::api::batch_enqueued_reserve::BatchEnqueuedTokenSettings;
use betterlite_core::api::batch_input_accounting::ports::{BatchFileSource, BatchModelAccess};
use betterlite_core::api::batch_output_usage::tokens::BatchTokenCounter;
use betterlite_http::proxy::ProxiedClient;
use betterlite_rate_limit::post_call_settlement::batch_enqueued::BatchEnqueuedTokenStore;
use betterlite_rate_limit::pre_call_hook::RateLimitPreCallHook;
use std::convert::Infallible;
use std::sync::Arc;
pub struct BatchPorts<Files, Access> {
    pub files: Files,
    pub access: Access,
    pub counter: Option<Arc<dyn BatchTokenCounter>>,
}
pub(crate) fn install_default_batch_limiter(
    hook: &Arc<RateLimitPreCallHook>,
    shared: BatchShared,
) -> Arc<dyn BatchEnqueuedTokenStore> {
    install_batch_with_ports(
        hook,
        shared,
        BatchPorts {
            files: ProviderFileSource::<ProxiedClient>::default(),
            access: KeyModelAccess,
            counter: None,
        },
    )
}
pub(crate) fn install_batch_limiter(
    hook: &Arc<RateLimitPreCallHook>,
    shared: BatchShared,
    runtime: ProviderFileRuntime,
) -> Arc<dyn BatchEnqueuedTokenStore> {
    let ProviderFileRuntime {
        client,
        policy,
        environment,
        settings,
    } = runtime;
    install_batch_with_ports(
        hook,
        shared,
        BatchPorts {
            files: ProviderFileSource::new(client, policy, environment, settings),
            access: KeyModelAccess,
            counter: None,
        },
    )
}
pub(crate) fn install_batch_with_ports<Files, Access>(
    hook: &Arc<RateLimitPreCallHook>,
    mut shared: BatchShared,
    ports: BatchPorts<Files, Access>,
) -> Arc<dyn BatchEnqueuedTokenStore>
where
    Files: BatchFileSource + 'static,
    Access: BatchModelAccess<Error = Infallible> + 'static,
{
    let store = build_batch_store(&mut shared);
    let counter = match ports.counter {
        Some(counter) => counter,
        None => Arc::new(InputTokenCounterPort {
            counter: Arc::clone(&hook.input_tokens),
        }),
    };
    let limiter =
        BatchRateLimiter::new(Arc::clone(hook), shared, ports.files, ports.access, counter);
    hook.assembly.set_batch_limiter(Arc::new(limiter));
    store
}
fn build_batch_store(shared: &mut BatchShared) -> Arc<dyn BatchEnqueuedTokenStore> {
    let service = EnqueuedTokenRefund {
        clock: Arc::clone(&shared.monotonic),
        scripts: shared.store_scripts.take(),
        store: Arc::clone(&shared.local_store),
        owner: shared.owner.clone(),
        settings: BatchEnqueuedTokenSettings::default(),
        limits: ApiLimits::default(),
    };
    Arc::new(UsageBatchTokenStore { service })
}
