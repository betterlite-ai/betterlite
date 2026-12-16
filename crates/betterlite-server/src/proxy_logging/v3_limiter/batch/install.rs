use super::ports::files::{KeyModelAccess, ProviderFileRuntime, ProviderFileSource};
use super::ports::inputs::InputTokenCounterPort;
use super::{BatchRateLimiter, BatchShared};
use crate::proxy_logging::v3_limiter::build_batch_store;
use betterlite_core::api::batch_enqueued_reserve::BatchEnqueuedTokenStore;
use betterlite_core::api::batch_input_accounting::ports::{BatchFileSource, BatchModelAccess};
use betterlite_core::api::batch_output_usage::tokens::BatchTokenCounter;
use betterlite_http::proxy::ProxiedClient;
use betterlite_rate_limit::pre_call_hook::RateLimitPreCallHook;
use std::{convert::Infallible, sync::Arc};
pub struct BatchPorts<Files, Access> {
    pub files: Files,
    pub access: Access,
    pub counter: Option<Arc<dyn BatchTokenCounter>>,
}
pub(crate) fn install_batch_limiter(
    hook: &Arc<RateLimitPreCallHook>,
    shared: BatchShared,
    runtime: Option<ProviderFileRuntime>,
) -> Arc<dyn BatchEnqueuedTokenStore> {
    let files = match runtime {
        Some(runtime) => ProviderFileSource::new(runtime),
        None => ProviderFileSource::<ProxiedClient>::default(),
    };
    install_batch_with_ports(
        hook,
        shared,
        BatchPorts {
            files,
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
