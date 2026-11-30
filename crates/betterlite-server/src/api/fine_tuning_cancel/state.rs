use std::sync::Arc;

use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::sections::request_body::Settings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::file_routing_ids::ManagedResourceAccessChecker;

use super::ports::{CancelHooks, CancelSdk, ResolvedModelExecutor};
use crate::api::fine_tuning_provider_config::FineTuningProviderConfig;
use crate::pre_call::key::PreCallKey;
use crate::pre_call_step::PreCall;
use crate::state::proxy_diagnostics;

// Everything the two cancel aliases resolve with, injected so the handler runs without the app
pub struct CancelState<K: PreCallKey> {
    pub pre_call: Arc<dyn PreCall<K>>,
    pub sdk: Arc<dyn CancelSdk>,
    pub resolved: Option<Arc<dyn ResolvedModelExecutor>>,
    pub hooks: Arc<dyn CancelHooks>,
    pub providers: Arc<FineTuningProviderConfig>,
    pub managed_files: Option<Arc<dyn ManagedResourceAccessChecker>>,
    pub require_managed_files: bool,
    pub proxy_diagnostics: Arc<proxy_diagnostics::Slot>,
    pub request_body: Settings,
    pub limits: ApiLimits,
    pub detailed_timing: DetailedTiming,
    pub version: String,
}
