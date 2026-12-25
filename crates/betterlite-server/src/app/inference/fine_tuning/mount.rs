use std::sync::Arc;

use axum::Router;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::api_boundaries::ApiLimits;

use super::hooks::RouteHooks;
use super::resolved::{RouterTuning, executor};
use super::sdk::SdkTuning;
use super::services::TuningServices;
use crate::api::fine_tuning_cancel::ports::{CancelState, ResolvedModelExecutor as CancelExecutor};
use crate::api::fine_tuning_provider_config::FineTuningProviderConfig;
use crate::api::fine_tuning_routes::ports::{ResolvedModelExecutor as TuningExecutor, TuningState};
use crate::api::{fine_tuning_cancel, fine_tuning_routes};
use crate::app::inference::pre_call::pre_call_step;
use crate::pre_call::step_port::PreCall;
use crate::state::{ServerState, proxy_diagnostics};

// the ports both fine-tuning states hold, each built once so the two routes share them
#[derive(Clone)]
struct Ports {
    pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
    sdk: Arc<SdkTuning>,
    hooks: Arc<RouteHooks>,
    resolved: Option<Arc<RouterTuning>>,
    // one config both routes read, so a later set_fine_tuning_config reaches both
    providers: Arc<FineTuningProviderConfig>,
    diagnostics: Arc<proxy_diagnostics::Slot>,
}

fn ports(state: &Arc<ServerState>) -> Ports {
    Ports {
        pre_call: pre_call_step(state),
        sdk: Arc::new(SdkTuning {
            services: Arc::new(TuningServices::new(state)),
        }),
        hooks: Arc::new(RouteHooks {
            logging: Arc::clone(&state.shared.proxy_logging),
            notices: Arc::clone(&state.proxy_diagnostics.notices),
            tasks: state.shared.http.tracker.clone(),
        }),
        resolved: executor(state),
        providers: Arc::new(FineTuningProviderConfig::new(
            &state.config.sections.fine_tuning_provider_config,
        )),
        diagnostics: Arc::new(proxy_diagnostics::Slot {
            notices: Arc::clone(&state.proxy_diagnostics.notices),
        }),
    }
}

// app.include_router(fine_tuning_router): the six job paths and both cancel aliases inside the key layers; the managed files hook is litellm_enterprise's, so no checker is installed
pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    let sections = &state.config.sections;
    let shared = ports(state);
    let held = shared.clone();
    let tuning = TuningState::<UserAPIKeyAuth> {
        pre_call: held.pre_call,
        sdk: held.sdk,
        resolved: held
            .resolved
            .map(|port| -> Arc<dyn TuningExecutor> { port }),
        hooks: held.hooks,
        providers: held.providers,
        managed_files: None,
        require_managed_files: sections.file_upload_options.require_managed_files,
        proxy_diagnostics: held.diagnostics,
        request_body: sections.request_body.clone(),
        limits: ApiLimits::default(),
        detailed_timing: sections.detailed_timing,
        version: env!("CARGO_PKG_VERSION").to_owned(),
    };
    let cancel = CancelState::<UserAPIKeyAuth> {
        pre_call: shared.pre_call,
        sdk: shared.sdk,
        resolved: shared
            .resolved
            .map(|port| -> Arc<dyn CancelExecutor> { port }),
        hooks: shared.hooks,
        providers: shared.providers,
        managed_files: None,
        require_managed_files: sections.file_upload_options.require_managed_files,
        proxy_diagnostics: shared.diagnostics,
        request_body: sections.request_body.clone(),
        limits: ApiLimits::default(),
        detailed_timing: sections.detailed_timing,
        version: env!("CARGO_PKG_VERSION").to_owned(),
    };
    router
        .merge(fine_tuning_routes::routes(Arc::new(tuning)))
        .merge(fine_tuning_cancel::routes(Arc::new(cancel)))
}
