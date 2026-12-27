use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::guardrail_params::params::LitellmParams;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::settings::GuardrailSettings;
use tokio_util::task::TaskTracker;

pub(super) use crate::guardrail_dispatch::tests::test_ports::ports;

use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrail_dispatch::ports::ClassPorts;
use crate::guardrail_dispatch::tests::test_ports::test_secrets;
use crate::guardrail_dispatch::tests::{install, row, runtime};

pub(super) fn env_ports(vars: &[(&str, &str)]) -> ClassPorts {
    let mut settings = ports();
    settings.secrets = test_secrets(vars);
    settings.environment = Arc::new(
        vars.iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect::<BTreeMap<String, String>>(),
    );
    settings
}

pub(super) async fn live_with(
    settings: ClassPorts,
    id: &str,
    params: &str,
) -> (LiveGuardrail, GuardrailBase) {
    let (held, store) = runtime(settings);
    install(&held, id, params).await;
    let callback = {
        let handler = held.handler().read().await;
        held.registry()
            .get_initialized_guardrail_callback(&handler, &format!("guard-{id}"))
            .unwrap()
    };
    let base = callback.base.clone();
    let live = LiveGuardrail::build(&callback, &store.ports).await.unwrap();
    (live, base)
}

pub(super) async fn live_with_tracker(
    settings: ClassPorts,
    id: &str,
    params: &str,
) -> (LiveGuardrail, GuardrailBase, TaskTracker) {
    let tracker = settings.client.tracker.clone();
    let (live, base) = live_with(settings, id, params).await;
    (live, base, tracker)
}

pub(super) async fn live_vendor(id: &str, params: &str) -> (LiveGuardrail, GuardrailBase) {
    live_with(ports(), id, params).await
}

pub(super) fn key(json: &str) -> UserAPIKeyAuth {
    let fields: BTreeMap<String, JsonData> = serde_json::from_str(json).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

pub(super) fn base_for(name: &str, mode: LitellmParamsMode) -> GuardrailBase {
    let mut base = GuardrailBase::new(GuardrailSettings::default(), false).unwrap();
    base.settings.guardrail_name = Some(name.to_owned());
    base.settings.event_hook = Some(mode);
    base
}

pub(super) fn one_mode(hook: &str) -> LitellmParamsMode {
    LitellmParamsMode::One(hook.to_owned())
}

pub(super) fn params(json: &str) -> LitellmParams {
    row("params", json).litellm_params
}
