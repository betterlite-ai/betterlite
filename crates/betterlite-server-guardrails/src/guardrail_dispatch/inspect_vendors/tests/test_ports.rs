use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_base::settings::GuardrailSettings;
use betterlite_guardrails::guardrail_registry::callback::GuardrailCallback;

use crate::guardrail_dispatch::inspect_vendors::common::ClassPorts;
use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrail_dispatch::tests::test_ports::ports;
use crate::guardrail_dispatch::tests::{install, runtime};

pub(super) fn env_ports(vars: &[(&str, &str)]) -> ClassPorts {
    let mut settings = ports();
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
    let live = LiveGuardrail::build(&callback, &store.ports).unwrap();
    (live, base)
}

pub(super) async fn live(id: &str, params: &str) -> (LiveGuardrail, GuardrailBase) {
    live_with(ports(), id, params).await
}

pub(super) async fn callback_for(id: &str, params: &str) -> Arc<GuardrailCallback> {
    let (held, _store) = runtime(ports());
    install(&held, id, params).await;
    let handler = held.handler().read().await;
    held.registry()
        .get_initialized_guardrail_callback(&handler, &format!("guard-{id}"))
        .unwrap()
}

pub(super) fn key(json: &str) -> UserAPIKeyAuth {
    let fields: BTreeMap<String, JsonData> = serde_json::from_str(json).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

pub(super) fn api_inputs(texts: Option<Vec<String>>, model: Option<&str>) -> GuardrailApiInputs {
    GuardrailApiInputs {
        texts,
        images: None,
        tools: None,
        tool_calls: None,
        structured_messages: None,
        model: model.map(str::to_owned),
        stream_holdback_chars: None,
    }
}

pub(super) fn texts(items: &[&str]) -> GuardrailApiInputs {
    api_inputs(
        Some(items.iter().map(|text| (*text).to_owned()).collect()),
        None,
    )
}

pub(super) fn sample_inputs() -> GuardrailApiInputs {
    api_inputs(Some(vec!["scan me".to_owned()]), Some("gpt-4o"))
}

pub(super) fn base_for(name: &str, mode: LitellmParamsMode) -> GuardrailBase {
    let mut settings = GuardrailSettings::default();
    settings.guardrail_name = Some(name.to_owned());
    settings.event_hook = Some(mode);
    GuardrailBase::new(settings, false).unwrap()
}

pub(super) fn one_mode(hook: &str) -> LitellmParamsMode {
    LitellmParamsMode::One(hook.to_owned())
}
