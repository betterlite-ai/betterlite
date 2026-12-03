mod tests;

use std::collections::BTreeMap;

use betterlite_config::sections::request_headers::Settings as HeadersSettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_intake::error::RequestIntakeError;
use betterlite_core::api::request_intake::input::{
    IntakePrincipal, RequestFacts, RequestIntakeInput,
};
use betterlite_core::api::request_intake::pipeline::RequestIntake;
use betterlite_core::api::request_intake::settings::{
    IntakeClock, IntakeFlag, IntakeSettings, IntakeSetup, NoopObserver, PlaintextDecryption,
};
use betterlite_core::api::request_model_overrides::RequestModelOverridesService;
use betterlite_core::api::request_setup_options::{
    RandomSessionIds, RequestSetupOptions, RequestSetupSettings,
};
use betterlite_models::decisions::Json;
use betterlite_oracle_helper_api::error::{ErrorCode, HelperError};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::registry::PolicyRegistry;
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::{Value, json};

const FORWARD_KEY: &str = "forward_llm_provider_auth_headers";
const OVERWRITE_KEY: &str = "overwrite_user_with_key_hash";
const TURN_OFF_KEY: &str = "turn_off_message_logging";
const KEY_HEADER_KEY: &str = "litellm_key_header_name";
const PARALLEL_KEY: &str = "global_max_parallel_requests";
const X_FORWARDED_KEY: &str = "use_x_forwarded_for";
const DROP_PARAMS_KEY: &str = "drop_params";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    calls: Vec<Call>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    data: RequestData,
    request: RequestSpec,
    principal: IntakePrincipal,
    via_virtual_key: bool,
    version: Option<String>,
    general_settings: Option<IndexMap<String, Json>>,
    #[serde(default)]
    litellm_settings: IndexMap<String, Json>,
    #[serde(default)]
    carried_budget: IndexMap<String, Json>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestSpec {
    method: String,
    url: String,
    route: String,
    #[serde(default)]
    query: Vec<(String, String)>,
    #[serde(default)]
    query_unavailable: bool,
    #[serde(default)]
    headers: Vec<(String, String)>,
    client_host: Option<String>,
    received_at: f64,
}

struct FixedClock(f64);

impl IntakeClock for FixedClock {
    fn now_seconds(&self) -> f64 {
        self.0
    }
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let mut calls = Vec::with_capacity(input.calls.len());
        for call in &input.calls {
            calls.push(run_call(call)?);
        }
        Ok(json!({ "calls": calls }))
    }
}

fn run_call(call: &Call) -> Result<Value, Box<HelperError>> {
    let settings = intake_settings(call);
    let setup = intake_setup();
    let headers = HeadersSettings::default();
    let overrides = RequestModelOverridesService::default();
    let policies = PolicyRegistry::default();
    let attachments = AttachmentRegistry::default();
    let clock = FixedClock(call.request.received_at);
    let observer = NoopObserver;
    let mut principal = call.principal.clone();
    principal.via_virtual_key = call.via_virtual_key;
    let intake = RequestIntake {
        settings: &settings,
        request_headers: &headers,
        setup: &setup,
        overrides: &overrides,
        policies: &policies,
        attachments: &attachments,
        clock: &clock,
        observer: &observer,
    };
    let result = intake
        .run(RequestIntakeInput {
            data: call.data.clone(),
            request: facts(&call.request),
            principal,
            version: call.version.clone(),
            carried_budget: call.carried_budget.clone(),
        })
        .map_err(|error| intake_error(&error))?;
    serde_json::to_value(result.data).map_err(|error| {
        Box::new(HelperError {
            class: "SerializationError".to_owned(),
            status: None,
            error_type: None,
            param: None,
            code: None,
            message: error.to_string(),
        })
    })
}

fn intake_setup() -> IntakeSetup {
    RequestSetupOptions {
        settings: RequestSetupSettings {
            callback_disabling: true,
            missing_session_id: None,
            otel_v2_enabled: false,
            default_team_settings: Vec::new(),
            allowed_hosts: Vec::new(),
        },
        session_ids: RandomSessionIds,
        decryption: PlaintextDecryption,
        environment: BTreeMap::new(),
    }
}

fn facts(spec: &RequestSpec) -> RequestFacts {
    RequestFacts {
        method: spec.method.clone(),
        url: spec.url.clone(),
        route: spec.route.clone(),
        query: spec.query.clone(),
        query_unavailable: spec.query_unavailable,
        headers: spec.headers.iter().cloned().collect(),
        excluded_header_names: Vec::new(),
        client_host: spec.client_host.clone(),
        received_at: Some(spec.received_at),
        parent_span: None,
    }
}

// the callable reads general_settings for truthiness first and the litellm module attribute second
fn intake_settings(call: &Call) -> IntakeSettings {
    let general = call.general_settings.as_ref();
    let supplied = general.is_some();
    let general_forward = general.is_some_and(|settings| {
        !settings.is_empty() && settings.get(FORWARD_KEY).is_some_and(truthy)
    });
    let module_forward = call.litellm_settings.get(FORWARD_KEY).is_some_and(truthy);
    IntakeSettings {
        forward_provider_auth: IntakeFlag(general_forward || module_forward),
        overwrite_user_with_key_hash: IntakeFlag(
            call.litellm_settings
                .get(OVERWRITE_KEY)
                .is_some_and(|flag| matches!(flag, Json::Bool(true))),
        ),
        turn_off_message_logging: IntakeFlag(
            call.litellm_settings
                .get(TURN_OFF_KEY)
                .is_some_and(|flag| matches!(flag, Json::Bool(true))),
        ),
        use_x_forwarded_for: IntakeFlag(
            general
                .and_then(|settings| settings.get(X_FORWARDED_KEY))
                .is_some_and(|flag| matches!(flag, Json::Bool(true))),
        ),
        general_settings_supplied: IntakeFlag(supplied),
        drop_params_configured: IntakeFlag(call.litellm_settings.contains_key(DROP_PARAMS_KEY)),
        otel_enabled: IntakeFlag(false),
        forward_traceparent: IntakeFlag(false),
        litellm_key_header_name: general
            .and_then(|settings| settings.get(KEY_HEADER_KEY))
            .and_then(text),
        global_max_parallel_requests: general
            .and_then(|settings| settings.get(PARALLEL_KEY))
            .and_then(integer),
        limits: ApiLimits::default(),
    }
}

fn truthy(value: &Json) -> bool {
    match value {
        Json::Null => false,
        Json::Bool(flag) => *flag,
        Json::Number(number) => number.as_i64().is_none_or(|amount| amount != 0),
        Json::Text(text) => !text.is_empty(),
        Json::List(items) => !items.is_empty(),
        Json::Object(map) => !map.is_empty(),
    }
}

fn text(value: &Json) -> Option<String> {
    match value {
        Json::Text(text) => Some(text.clone()),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}

fn integer(value: &Json) -> Option<i64> {
    match value {
        Json::Number(number) => number.as_i64(),
        Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => None,
    }
}

fn intake_error(error: &RequestIntakeError) -> Box<HelperError> {
    let facts = error.facts();
    Box::new(HelperError {
        class: "RequestIntakeError".to_owned(),
        status: Some(facts.status),
        error_type: Some(Some(facts.error_type.to_owned())),
        param: Some(facts.param),
        code: Some(Some(ErrorCode::Text(facts.code.to_owned()))),
        message: error.to_string(),
    })
}
