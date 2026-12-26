use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_guardrails::guardrail_base::settings::{GuardrailSettings, GuardrailSwitches};

pub mod aporia;
pub mod error;
pub mod lakera;
mod tests;

// the CustomGuardrail keyword arguments the two legacy classes pass; every other one keeps CustomGuardrail's default
fn legacy_settings(
    guardrail_name: Option<String>,
    supported_event_hooks: Vec<GuardrailEventHooks>,
    event_hook: Option<LitellmParamsMode>,
    default_on: bool,
) -> GuardrailSettings {
    GuardrailSettings {
        guardrail_name,
        supported_event_hooks: Some(supported_event_hooks),
        event_hook,
        default_on,
        mask_request_content: false,
        mask_response_content: false,
        violation_message_template: None,
        end_session_after_n_fails: None,
        on_violation: None,
        realtime_violation_message: None,
        on_sensitive_data: None,
        sensitive_data_route_to_model: None,
        sticky_session_routing: true,
        run_in_parallel: false,
        scan_raw_request: false,
        only_scan_new_messages: false,
        timeout: None,
        switches: GuardrailSwitches::default(),
    }
}
